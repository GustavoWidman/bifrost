//! A folder or a file of this machine as a site: what a bridge to one leads to, and the server
//! that answers for it.
//!
//! Every request looks at the disk anew, so that a rebuild shows on the next reload. Whoever has
//! the address may be a stranger, so nothing outside of the folder is ever sent, and nothing in
//! it whose name starts with a dot.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_NONE_MATCH, IF_RANGE, LOCATION, RANGE,
};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream;
use rustix::fs::{Mode, OFlags, open, openat};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

/// The longest path, which is as long as Linux takes one.
const PATH_BYTES: usize = 4096;
/// How much of a file is read at once.
const CHUNK: u64 = 64 * 1024;

/// What a folder answers with at its own address.
const FRONT: &str = "index.html";
/// What a folder answers with where it has nothing.
const LOST: &str = "404.html";
/// The one name with a dot in front that is meant for strangers.
const WELL_KNOWN: &str = ".well-known";

/// Browsers ask again each time, and are told when nothing changed.
const FRESH: &str = "no-cache";
const NOTHING: &str = "there is nothing at this address\n";
const READ_ONLY: &str = "these files can only be read: use GET or HEAD\n";

/// A folder or a file of this machine that a bridge leads to, by its absolute path.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Files(String);

impl Files {
    /// What `path` names on the command line, seen from the working directory.
    ///
    /// A link at the end of it stays a link, so that it can be pointed elsewhere while the bridge
    /// is open. All else is resolved, so that one folder has one name, also on a disk to which
    /// `Site` and `site` are the same.
    pub fn find(path: &str) -> Result<Self, String> {
        let cannot = |error: io::Error| match error.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory => {
                format!("there is nothing at {path:?}. check the path, or build it first")
            }
            _ => format!("cannot look at {path:?}: {error}"),
        };
        let given = Path::new(path);
        let found = match (given.parent(), given.file_name()) {
            (Some(parent), Some(name)) => {
                let parent = match parent.as_os_str().is_empty() {
                    true => Path::new("."),
                    false => parent,
                };
                let itself = fs::canonicalize(parent).map_err(cannot)?.join(name);
                match fs::symlink_metadata(&itself).map_err(cannot)?.is_symlink() {
                    true => itself,
                    false => fs::canonicalize(itself).map_err(cannot)?,
                }
            }
            _ => fs::canonicalize(given).map_err(cannot)?,
        };
        let metadata = fs::metadata(&found).map_err(cannot)?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(format!(
                "{path:?} is neither a folder nor a regular file. name one of those"
            ));
        }
        if holds_home(&metadata) {
            return Err(format!(
                "{path:?} has your whole home folder in it, which is too much to make public. \
                 name a folder inside of it"
            ));
        }
        match found.into_os_string().into_string() {
            Ok(found) => found.try_into(),
            Err(found) => Err(format!(
                "{found:?} is not UTF-8, which a bridge can't lead to. rename it"
            )),
        }
    }

    pub fn path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// Whether the address itself answers: true for a file, and for a folder with an index.html.
    pub fn has_front_page(&self) -> bool {
        matches!(self.look(&Uri::from_static("/")), Target::Page(_))
    }

    /// What is at `uri` right now.
    fn look(&self, uri: &Uri) -> Target {
        let Ok(root) = fs::canonicalize(self.path()) else {
            return Target::Missing(None);
        };
        let wanted = Wanted::parse(uri.path());
        match root.is_dir() {
            true => {
                let found = wanted.and_then(|wanted| in_folder(&root, &wanted, uri));
                found.unwrap_or_else(|| Target::Missing(page(&root, &[LOST])))
            }
            false => {
                let name = self.path().file_name();
                let itself = wanted.filter(|wanted| match wanted.names.as_slice() {
                    [] => true,
                    [only] => !wanted.folder && Some(OsStr::new(only)) == name,
                    _ => false,
                });
                match itself.and_then(|_| Page::open(&root, Path::new(""), self.path())) {
                    Some(page) => Target::Page(page),
                    None => Target::Missing(None),
                }
            }
        }
    }
}

impl TryFrom<String> for Files {
    type Error = String;

    fn try_from(path: String) -> Result<Self, String> {
        let refuse = |why| Err(format!("a bridge can't lead to {path:?}: {why}"));
        match path.as_str() {
            text if !text.starts_with('/') => refuse("its path has to start with a /"),
            text if text.len() > PATH_BYTES => refuse("its path is longer than 4096 bytes"),
            text if text.contains(char::is_control) => {
                refuse("its path has control characters. rename it")
            }
            _ => Ok(Self(path)),
        }
    }
}

impl From<Files> for String {
    fn from(files: Files) -> Self {
        files.0
    }
}

impl fmt::Display for Files {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&self.0)
    }
}

/// Whether a folder is the home folder or one above it, under whatever name.
fn holds_home(folder: &fs::Metadata) -> bool {
    let home = std::env::var_os("HOME").unwrap_or_default();
    let home = fs::canonicalize(&home).unwrap_or_else(|_| home.into());
    // where macos has the disk that every home folder is on a second time
    let disk = Path::new("/System/Volumes/Data");
    home.ancestors()
        .chain(disk.ancestors())
        .filter_map(|above| fs::metadata(above).ok())
        .any(|above| (above.dev(), above.ino()) == (folder.dev(), folder.ino()))
}

/// The path of a request, decoded.
struct Wanted {
    names: Vec<String>,
    /// Whether it ends in a `/`.
    folder: bool,
}

impl Wanted {
    fn parse(path: &str) -> Option<Self> {
        let mut names = path
            .strip_prefix('/')?
            .split('/')
            .map(decode)
            .collect::<Option<Vec<String>>>()?;
        let folder = names.pop_if(|last| last.is_empty()).is_some();
        let plain =
            |name: &String| !name.is_empty() && name != ".." && !name.contains(['/', '\\', '\0']);
        names.iter().all(plain).then_some(Self { names, folder })
    }
}

/// Decodes the percent signs in one part of a path, once.
fn decode(part: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(part.len());
    let mut bytes = part.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                u8::try_from(digit()? * 16 + digit()?).ok()?
            }
            byte => byte,
        });
    }
    String::from_utf8(decoded).ok()
}

/// What a request leads to.
enum Target {
    Page(Page),
    /// The same address with a `/` at its end, from which a folder's own links work.
    Redirect(String),
    /// Nothing, with the folder's own page to say so if it has one.
    Missing(Option<Page>),
}

fn in_folder(root: &Path, wanted: &Wanted, uri: &Uri) -> Option<Target> {
    let mut names: Vec<&str> = wanted.names.iter().map(String::as_str).collect();
    if wanted.folder {
        names.push(FRONT);
        return page(root, &names).map(Target::Page);
    }
    if let Some(page) = page(root, &names) {
        return Some(Target::Page(page));
    }
    let front = [names.as_slice(), &[FRONT]].concat();
    if page(root, &front).is_some() {
        // the path has a name after its first slash, so this never names another host
        let query = uri.query().map(|query| format!("?{query}"));
        let there = format!("{}/{}", uri.path(), query.unwrap_or_default());
        return Some(Target::Redirect(there));
    }
    let clean = format!("{}.html", names.pop()?);
    names.push(&clean);
    page(root, &names).map(Target::Page)
}

/// The file that `names` lead to from `root`, if strangers may have it. A link may lead to it as
/// long as it stays inside.
fn page(root: &Path, names: &[&str]) -> Option<Page> {
    if !names.iter().all(|name| shown(OsStr::new(name))) {
        return None;
    }
    let asked = root.join(names.join("/"));
    let real = fs::canonicalize(&asked).ok()?;
    let inside = real.strip_prefix(root).ok()?;
    match inside.iter().all(shown) {
        true => Page::open(root, inside, &asked),
        false => None,
    }
}

/// Opens what is at `inside` below `root`, or `root` itself if that is empty. Neither path has a
/// link in it when it is looked up, and one that is there by now may lead anywhere, so none is
/// followed on the way.
fn open_inside(root: &Path, inside: &Path) -> io::Result<File> {
    // to open a named pipe would otherwise wait for somebody to write to it
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut at = open(root, flags, Mode::empty())?;
    for name in inside {
        at = openat(&at, name, flags, Mode::empty())?;
    }
    Ok(at.into())
}

fn shown(name: &OsStr) -> bool {
    !name.as_encoded_bytes().starts_with(b".") || name == WELL_KNOWN
}

/// An open file, and what is said about it.
struct Page {
    file: File,
    size: u64,
    kind: &'static str,
    /// Differs once the file is written to or replaced.
    tag: String,
}

impl Page {
    /// Opens the regular file at `inside` below `root`, whose type goes by the name it was asked
    /// for by.
    fn open(root: &Path, inside: &Path, asked: &Path) -> Option<Self> {
        let file = open_inside(root, inside).ok()?;
        let metadata = file.metadata().ok().filter(fs::Metadata::is_file)?;
        let written = i128::from(metadata.mtime()) * 1_000_000_000;
        let written = written + i128::from(metadata.mtime_nsec());
        let (size, inode) = (metadata.len(), metadata.ino());
        Some(Self {
            file,
            size,
            kind: kind(asked),
            tag: format!("\"{size:x}-{written:x}-{inode:x}\""),
        })
    }

    /// Answers a request for this page, or for a part of it.
    fn answer(self, method: &Method, headers: &HeaderMap) -> Response {
        let (size, tag) = (self.size, self.tag.clone());
        let about = [
            (CACHE_CONTROL, FRESH),
            (ACCEPT_RANGES, "bytes"),
            (ETAG, &tag),
        ];
        if has(headers, &tag) {
            let length = [(CONTENT_LENGTH, size)];
            return (StatusCode::NOT_MODIFIED, about, length).into_response();
        }
        let same = headers.get(IF_RANGE).is_none_or(|known| *known == *tag);
        let range = headers
            .get(RANGE)
            .filter(|_| same && *method == Method::GET);
        let part = match range.and_then(|range| range.to_str().ok()) {
            Some(range) => Part::parse(range, size),
            None => Part::Whole,
        };
        let (status, range, bytes) = match part {
            Part::Whole => (StatusCode::OK, None, 0..size),
            Part::Bytes(bytes) => {
                let range = format!("bytes {}-{}/{size}", bytes.start, bytes.end - 1);
                (StatusCode::PARTIAL_CONTENT, Some(range), bytes)
            }
            Part::Outside => {
                let range = format!("bytes */{size}");
                (StatusCode::RANGE_NOT_SATISFIABLE, Some(range), 0..0)
            }
        };
        let range = range.map(|range| [(CONTENT_RANGE, range)]);
        (status, about, range, self.send(bytes)).into_response()
    }

    /// The `bytes` of the file with their length and type, read as the client takes them.
    fn send(self, bytes: Range<u64>) -> Response {
        let kind = [(CONTENT_TYPE, self.kind)];
        let length = [(CONTENT_LENGTH, bytes.end - bytes.start)];
        let chunks = stream::try_unfold((self.file, bytes), async |(file, left)| {
            if left.is_empty() {
                return Ok(None);
            }
            let next = left.start..left.end.min(left.start + CHUNK);
            let rest = next.end..left.end;
            let (chunk, file) = spawn_blocking(move || (read(&file, next), file)).await?;
            Ok::<_, io::Error>(Some((chunk?, (file, rest))))
        });
        (kind, length, Body::from_stream(chunks)).into_response()
    }
}

/// Reads `bytes` of the file. One that has become shorter is an error, which ends the connection,
/// as the client waits for the length it was told.
fn read(file: &File, bytes: Range<u64>) -> io::Result<Vec<u8>> {
    let length = usize::try_from(bytes.end - bytes.start).map_err(io::Error::other)?;
    let mut chunk = vec![0; length];
    file.read_exact_at(&mut chunk, bytes.start)?;
    Ok(chunk)
}

/// What a `Range` asks for.
#[derive(Debug, PartialEq, Eq)]
enum Part {
    /// All of it, as for any range that is not understood.
    Whole,
    Bytes(Range<u64>),
    /// Nothing the file has.
    Outside,
}

impl Part {
    fn parse(range: &str, size: u64) -> Self {
        let bounds = range
            .split_once('=')
            .filter(|(unit, _)| unit.trim().eq_ignore_ascii_case("bytes"))
            .and_then(|(_, range)| range.trim().split_once('-'));
        let Some((first, last)) = bounds else {
            return Self::Whole;
        };
        let bytes = match (first, last, number(first), number(last)) {
            ("", _, _, Some(length)) => size.saturating_sub(length)..size,
            (_, "", Some(first), _) => first..size,
            (_, _, Some(first), Some(last)) if first <= last => {
                first..last.saturating_add(1).min(size)
            }
            _ => return Self::Whole,
        };
        match bytes.is_empty() {
            true => Self::Outside,
            false => Self::Bytes(bytes),
        }
    }
}

/// The number `digits` write, or the largest there is when it is larger.
fn number(digits: &str) -> Option<u64> {
    let plain = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    plain.then(|| digits.parse().unwrap_or(u64::MAX))
}

/// Whether the client says that it has the file with `tag` already.
fn has(headers: &HeaderMap, tag: &str) -> bool {
    let tags = headers.get_all(IF_NONE_MATCH).into_iter();
    tags.filter_map(|tags| tags.to_str().ok())
        .flat_map(|tags| tags.split(','))
        .map(str::trim)
        .any(|known| known == "*" || known.strip_prefix("W/").unwrap_or(known) == tag)
}

/// The type of a file, by the end of its name.
fn kind(path: &Path) -> &'static str {
    let end = path.extension().unwrap_or_default().to_ascii_lowercase();
    match end.to_str().unwrap_or_default() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "xml" => "text/xml; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "glb" => "model/gltf-binary",
        _ => "application/octet-stream",
    }
}

/// Answers requests with `files`.
pub fn router(files: Files) -> Router {
    Router::new()
        .fallback(get(answer).fallback(refuse))
        .with_state(files)
}

async fn answer(
    State(files): State<Files>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let fresh = [(CACHE_CONTROL, FRESH)];
    match spawn_blocking(move || files.look(&uri)).await {
        Ok(Target::Page(page)) => page.answer(&method, &headers),
        Ok(Target::Redirect(there)) => {
            let there = [(LOCATION, there)];
            (StatusCode::PERMANENT_REDIRECT, fresh, there).into_response()
        }
        Ok(Target::Missing(Some(page))) => {
            let whole = 0..page.size;
            (StatusCode::NOT_FOUND, fresh, page.send(whole)).into_response()
        }
        Ok(Target::Missing(None)) => (StatusCode::NOT_FOUND, fresh, NOTHING).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn refuse() -> Response {
    let allow = [(ALLOW, "GET, HEAD")];
    (StatusCode::METHOD_NOT_ALLOWED, allow, READ_ONLY).into_response()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;

    /// A folder with files in it, next to one that is none of a stranger's business.
    struct Site {
        temp: TempDir,
        address: SocketAddr,
    }

    impl Site {
        fn of(files: &[(&str, &str)]) -> Self {
            Self::at("site", files)
        }

        /// Serves what is at `path` once `files` are written.
        fn at(path: &str, files: &[(&str, &str)]) -> Self {
            let temp = tempfile::tempdir().unwrap();
            write(temp.path(), "outside/secret.txt", "secret");
            for (name, text) in files {
                write(&temp.path().join("site"), name, text);
            }
            let address = serve(find(&temp.path().join(path)).unwrap());
            Self { temp, address }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.temp.path().join("site").join(name)
        }

        fn write(&self, name: &str, text: &str) {
            write(&self.temp.path().join("site"), name, text);
        }

        fn ask(&self, method: &str, path: &str, headers: &[&str]) -> Answer {
            let mut stream = self.send(method, path, headers);
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).unwrap();
            let end = answer
                .windows(4)
                .position(|end| end == b"\r\n\r\n")
                .unwrap();
            Answer {
                head: String::from_utf8(answer[..end].to_vec()).unwrap(),
                body: String::from_utf8(answer[end + 4..].to_vec()).unwrap(),
            }
        }

        fn send(&self, method: &str, path: &str, headers: &[&str]) -> TcpStream {
            let mut stream = TcpStream::connect(self.address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut request =
                format!("{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n");
            for header in headers {
                request += &format!("{header}\r\n");
            }
            write!(stream, "{request}\r\n").unwrap();
            stream
        }

        fn get(&self, path: &str) -> Answer {
            self.ask("GET", path, &[])
        }

        /// The status and the body, which is most of what there is to say.
        fn says(&self, path: &str) -> (u16, String) {
            let answer = self.get(path);
            (answer.status(), answer.body)
        }
    }

    struct Answer {
        head: String,
        body: String,
    }

    impl Answer {
        fn status(&self) -> u16 {
            self.head.split(' ').nth(1).unwrap().parse().unwrap()
        }

        fn header(&self, name: &str) -> Option<&str> {
            let mut lines = self.head.lines().filter_map(|line| line.split_once(": "));
            lines
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        }
    }

    fn write(folder: &Path, name: &str, text: &str) {
        let path = folder.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn find(path: &Path) -> Result<Files, String> {
        Files::find(path.to_str().unwrap())
    }

    /// Serves `files` on one thread, as a relay does.
    fn serve(files: Files) -> SocketAddr {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, router(files)).await.unwrap();
            });
        });
        address
    }

    fn ok(body: &str) -> (u16, String) {
        (200, body.to_owned())
    }

    fn nothing() -> (u16, String) {
        (404, NOTHING.to_owned())
    }

    #[test]
    fn a_folder_answers_with_its_files() {
        let site = Site::of(&[
            ("index.html", "front"),
            ("a/b.css", "style"),
            ("a/index.html", "a's front"),
            ("a b/caf\u{e9}.txt", "coffee"),
            ("100%25.txt", "once"),
            ("empty.txt", ""),
            ("bare/page.txt", "page"),
        ]);
        assert_eq!(site.says("/"), ok("front"));
        assert_eq!(site.says("/?x=1"), ok("front"));
        assert_eq!(site.says("/index.html"), ok("front"));
        assert_eq!(site.says("/a/b.css"), ok("style"));
        assert_eq!(site.says("/a/"), ok("a's front"));
        assert_eq!(site.says("/a%20b/caf%C3%a9.txt"), ok("coffee"));
        assert_eq!(site.says("/100%2525.txt"), ok("once"));
        assert_eq!(site.says("/empty.txt"), ok(""));
        for path in ["/bare/", "/bare", "/b.css", "/a/b.css/", "/a/b.css/c"] {
            assert_eq!(site.says(path), nothing(), "{path}");
        }
    }

    #[test]
    fn a_folder_without_its_slash_leads_to_the_one_with_it() {
        let site = Site::of(&[("a b/c/index.html", "front")]);
        for (path, there) in [
            ("/a%20b/c", "/a%20b/c/"),
            ("/a%20b/c?x=1&to=//y", "/a%20b/c/?x=1&to=//y"),
        ] {
            let answer = site.get(path);
            assert_eq!(
                (answer.status(), answer.header("location")),
                (308, Some(there))
            );
        }
    }

    #[test]
    fn a_redirect_never_leads_to_another_host() {
        let site = Site::of(&[("evil.example/index.html", "front")]);
        assert_eq!(site.get("/evil.example").status(), 308);
        for path in [
            "//evil.example",
            "///evil.example",
            "/%2fevil.example",
            "/%5cevil.example",
            "/\\evil.example",
            "/.//evil.example",
        ] {
            let answer = site.get(path);
            assert_eq!(answer.header("location"), None, "{path}");
            assert!(answer.status() >= 400, "{path}");
        }
    }

    #[test]
    fn a_page_is_found_without_its_html() {
        let site = Site::of(&[
            ("about.html", "about"),
            ("both", "file"),
            ("both.html", "page"),
            ("blog.html", "blog"),
            ("blog/first.html", "first"),
            ("docs.html", "page"),
            ("docs/index.html", "front"),
        ]);
        assert_eq!(site.says("/about"), ok("about"));
        assert_eq!(site.says("/both"), ok("file"));
        assert_eq!(site.says("/blog"), ok("blog"));
        assert_eq!(site.says("/blog/first"), ok("first"));
        assert_eq!(site.get("/docs").status(), 308);
        assert_eq!(site.says("/about/"), nothing());
    }

    #[test]
    fn a_folder_may_have_its_own_page_for_what_is_missing() {
        let site = Site::of(&[("404.html", "lost"), (".env", "secret")]);
        for path in [
            "/nowhere",
            "/nowhere/",
            "/",
            "/.env",
            "/%2e%2e/outside",
            "/%ff",
        ] {
            let answer = site.get(path);
            assert_eq!(
                (answer.status(), answer.body.as_str()),
                (404, "lost"),
                "{path}"
            );
            assert_eq!(
                answer.header("content-type"),
                Some("text/html; charset=utf-8")
            );
            assert_eq!(answer.header("etag"), None);
        }
        let part = site.ask("GET", "/nowhere", &["Range: bytes=0-1", "If-None-Match: *"]);
        assert_eq!((part.status(), part.body.as_str()), (404, "lost"));
    }

    #[test]
    fn nothing_outside_of_the_folder_is_sent() {
        let site = Site::of(&[("a/b.txt", "inside")]);
        write(site.temp.path(), "site-next/secret.txt", "secret");
        symlink("../outside/secret.txt", site.path("file")).unwrap();
        symlink("../outside", site.path("folder")).unwrap();
        symlink(site.temp.path().join("site-next"), site.path("next")).unwrap();
        symlink("a", site.path("within")).unwrap();
        assert_eq!(site.says("/within/b.txt"), ok("inside"));
        for path in [
            "/file",
            "/folder/secret.txt",
            "/next/secret.txt",
            "/../outside/secret.txt",
            "/a/../../outside/secret.txt",
            "/%2e%2e/outside/secret.txt",
            "/.%2E/outside/secret.txt",
            "/..%2foutside%2fsecret.txt",
            "/%2e%2e%2foutside%2fsecret.txt",
            "/%252e%252e/outside/secret.txt",
            "/..\\outside\\secret.txt",
            "/..%5coutside%5csecret.txt",
        ] {
            assert_eq!(site.says(path), nothing(), "{path}");
        }
    }

    #[test]
    fn a_link_that_takes_the_place_of_a_folder_is_not_followed() {
        let site = Site::of(&[("a/b/c.txt", "inside")]);
        let root = fs::canonicalize(site.path("")).unwrap();
        let opens = |path: &str| open_inside(&root, Path::new(path)).is_ok();
        assert!(opens("a/b/c.txt"));
        symlink("../outside", site.path("folder")).unwrap();
        symlink("b", site.path("a/link")).unwrap();
        symlink("c.txt", site.path("a/b/link.txt")).unwrap();
        for path in ["folder/secret.txt", "a/link/c.txt", "a/b/link.txt"] {
            assert!(fs::read(root.join(path)).is_ok() && !opens(path), "{path}");
        }
    }

    #[test]
    fn a_path_that_is_no_plain_path_leads_nowhere() {
        let site = Site::of(&[("index.html", "front"), ("a/b.txt", "text")]);
        assert_eq!(site.says("/a/b.txt"), ok("text"));
        for path in [
            "/a%2fb.txt",
            "/a//b.txt",
            "//a/b.txt",
            "/a/./b.txt",
            "/a/../a/b.txt",
            "/a/%2e%2e/a/b.txt",
            "/a/b.txt%00",
            "/a/b.txt%00.html",
            "/a%5cb.txt",
            "/%ff",
            "/%c0%ae%c0%ae/a",
            "/%",
            "/%2",
            "/%zz",
            "/%+1",
        ] {
            assert_eq!(site.says(path), nothing(), "{path}");
        }
    }

    #[test]
    fn a_name_that_starts_with_a_dot_is_never_sent() {
        let site = Site::of(&[
            (".env", "secret"),
            (".git/config", "secret"),
            ("a/.htpasswd", "secret"),
            (".hidden/index.html", "secret"),
            (".page.html", "secret"),
            (".well-known/security.txt", "contact"),
            (".well-known/.env", "secret"),
        ]);
        symlink(".env", site.path("env.txt")).unwrap();
        symlink(".git", site.path("git")).unwrap();
        assert_eq!(site.says("/.well-known/security.txt"), ok("contact"));
        for path in [
            "/.env",
            "/%2eenv",
            "/.git/config",
            "/a/.htpasswd",
            "/.hidden",
            "/.hidden/",
            "/.page",
            "/.well-known/.env",
            "/env.txt",
            "/git/config",
        ] {
            assert_eq!(site.says(path), nothing(), "{path}");
        }
    }

    #[test]
    fn a_folder_below_a_hidden_one_is_served() {
        let site = Site::at("site/.output/public", &[(".output/public/a.txt", "text")]);
        assert_eq!(site.says("/a.txt"), ok("text"));
    }

    #[test]
    fn a_named_pipe_is_not_waited_for() {
        let site = Site::of(&[("a.txt", "text")]);
        let made = Command::new("mkfifo").arg(site.path("pipe")).status();
        assert!(made.unwrap().success());
        assert_eq!(site.says("/pipe"), nothing());
        assert_eq!(site.says("/a.txt"), ok("text"));
        assert!(find(&site.path("pipe")).is_err());
    }

    #[test]
    fn a_single_file_is_all_there_is() {
        let site = Site::at(
            "site/my report.html",
            &[
                ("my report.html", "report"),
                ("other.txt", "secret"),
                ("404.html", "lost"),
            ],
        );
        assert_eq!(site.says("/"), ok("report"));
        assert_eq!(site.says("/my%20report.html"), ok("report"));
        let kind = site.get("/");
        assert_eq!(
            kind.header("content-type"),
            Some("text/html; charset=utf-8")
        );
        for path in [
            "/other.txt",
            "/my%20report",
            "/my%20report.html/",
            "/a/my%20report.html",
        ] {
            assert_eq!(site.says(path), nothing(), "{path}");
        }
    }

    #[test]
    fn files_are_only_read() {
        let site = Site::of(&[("index.html", "front")]);
        for method in ["POST", "PUT", "DELETE", "OPTIONS", "PROPFIND"] {
            let answer = site.ask(method, "/", &[]);
            assert_eq!(answer.status(), 405, "{method}");
            assert_eq!(answer.header("allow"), Some("GET, HEAD"));
        }
    }

    #[test]
    fn a_head_says_what_a_get_would_send() {
        let site = Site::of(&[("a.txt", "0123456789")]);
        let (get, head) = (site.get("/a.txt"), site.ask("HEAD", "/a.txt", &[]));
        assert_eq!((head.status(), head.body.as_str()), (200, ""));
        for name in [
            "content-length",
            "content-type",
            "etag",
            "accept-ranges",
            "cache-control",
        ] {
            assert!(get.header(name).is_some(), "{name}");
            assert_eq!(head.header(name), get.header(name), "{name}");
        }
        assert_eq!(head.header("content-length"), Some("10"));
        assert_eq!(head.header("accept-ranges"), Some("bytes"));
        assert_eq!(head.header("cache-control"), Some("no-cache"));
    }

    #[test]
    fn the_type_goes_by_the_name() {
        let site = Site::of(&[("index.html", "front")]);
        for (name, kind) in [
            ("a.HTML", "text/html; charset=utf-8"),
            ("a.min.js", "text/javascript; charset=utf-8"),
            ("a.svg", "image/svg+xml"),
            ("a.mp4", "video/mp4"),
            ("a.xyz", "application/octet-stream"),
            ("html", "application/octet-stream"),
        ] {
            site.write(name, "x");
            let answer = site.get(&format!("/{name}"));
            assert_eq!(answer.header("content-type"), Some(kind), "{name}");
        }
    }

    #[test]
    fn a_file_the_browser_has_is_not_sent_again() {
        let site = Site::of(&[("a.txt", "one")]);
        let tag = site.get("/a.txt").header("etag").unwrap().to_owned();
        assert!(tag.starts_with('"') && tag.ends_with('"'), "{tag}");
        let status = |known: &str| {
            let answer = site.ask("GET", "/a.txt", &[&format!("If-None-Match: {known}")]);
            assert_eq!(answer.body.is_empty(), answer.status() == 304);
            answer.status()
        };
        for known in [
            &tag,
            "*",
            &format!("W/{tag}"),
            &format!("\"x\", W/\"y\" , {tag}"),
        ] {
            assert_eq!(status(known), 304, "{known}");
        }
        assert_eq!(status("\"x\""), 200);
        // the same length each time. a copy may keep the time, and an edit keeps the inode
        let written = |file: &str| fs::metadata(site.path(file)).unwrap().modified().unwrap();
        let set = |file: &str, time| {
            let file = File::options().write(true).open(site.path(file)).unwrap();
            file.set_modified(time).unwrap();
        };
        let time = written("a.txt");
        site.write("new", "two");
        set("new", time);
        fs::rename(site.path("new"), site.path("a.txt")).unwrap();
        assert_eq!(status(&tag), 200);
        let tag = site.get("/a.txt").header("etag").unwrap().to_owned();
        site.write("a.txt", "six");
        set("a.txt", time + Duration::from_nanos(1000));
        assert_eq!(status(&tag), 200);
    }

    #[test]
    fn a_part_of_a_file_is_sent_alone() {
        let site = Site::of(&[("a.mp4", "0123456789"), ("empty", "")]);
        let ask = |path, range: &str| {
            let answer = site.ask("GET", path, &[&format!("Range: {range}")]);
            let length = answer.header("content-length").unwrap().to_owned();
            assert_eq!(length, answer.body.len().to_string());
            let range = answer.header("content-range").map(str::to_owned);
            (answer.status(), range, answer.body)
        };
        for (range, bounds, body) in [
            ("bytes=0-1", "0-1", "01"),
            ("bytes=3-3", "3-3", "3"),
            ("Bytes=4-", "4-9", "456789"),
            ("bytes=-3", "7-9", "789"),
            ("bytes=-30", "0-9", "0123456789"),
            ("bytes=8-99999999999999999999999", "8-9", "89"),
        ] {
            let said = (206, Some(format!("bytes {bounds}/10")), body.to_owned());
            assert_eq!(ask("/a.mp4", range), said, "{range}");
        }
        for range in ["bytes=10-", "bytes=10-12", "bytes=-0"] {
            let said = (416, Some("bytes */10".to_owned()), String::new());
            assert_eq!(ask("/a.mp4", range), said, "{range}");
        }
        assert_eq!(ask("/empty", "bytes=0-").0, 416);
        for range in [
            "bytes=0-1,3-4",
            "bytes=5-2",
            "bytes=-",
            "bytes=a-b",
            "bytes=+1-2",
            "bytes=--1",
            "lines=0-1",
            "0-1",
        ] {
            assert_eq!(
                ask("/a.mp4", range),
                (200, None, "0123456789".to_owned()),
                "{range}"
            );
        }
    }

    #[test]
    fn a_part_of_another_version_is_the_whole_file() {
        let site = Site::of(&[("a.mp4", "0123456789")]);
        let tag = site.get("/a.mp4").header("etag").unwrap().to_owned();
        let status = |tag: &str| {
            let headers = ["Range: bytes=0-1", &format!("If-Range: {tag}")];
            site.ask("GET", "/a.mp4", &headers).status()
        };
        assert_eq!(status(&tag), 206);
        assert_eq!(status("\"x\""), 200);
        assert_eq!(status(&format!("W/{tag}")), 200);
        assert_eq!(status("Wed, 21 Oct 2065 07:28:00 GMT"), 200);
    }

    #[test]
    fn a_large_file_comes_whole() {
        let text: String = (0..40_000).map(|line| format!("{line}\n")).collect();
        let site = Site::of(&[("a.txt", &text)]);
        assert!(site.get("/a.txt").body == text);
        let part = site.ask("GET", "/a.txt", &["Range: bytes=65000-200000"]);
        assert!(part.body == text[65000..=200_000]);
    }

    #[test]
    fn a_file_that_shrinks_ends_the_connection() {
        let site = Site::of(&[("a.bin", "")]);
        let size = 64 << 20;
        let file = File::options()
            .write(true)
            .open(site.path("a.bin"))
            .unwrap();
        file.set_len(size).unwrap();
        let mut stream = site.send("GET", "/a.bin", &[]);
        stream.read_exact(&mut [0; 1024]).unwrap();
        file.set_len(1024).unwrap();
        // whether it ends in order or is reset, it ends before the time to read is over
        let mut rest = Vec::new();
        if let Err(error) = stream.read_to_end(&mut rest) {
            assert_eq!(error.kind(), ErrorKind::ConnectionReset);
        }
        assert!((rest.len() as u64) < size - 1024);
    }

    #[test]
    fn a_rebuild_shows_on_the_next_request() {
        let site = Site::of(&[("index.html", "old")]);
        assert_eq!(site.says("/"), ok("old"));
        fs::remove_dir_all(site.path("")).unwrap();
        assert_eq!(site.says("/"), nothing());
        site.write("index.html", "new");
        assert_eq!(site.says("/"), ok("new"));
    }

    #[test]
    fn a_link_is_followed_to_where_it_leads_now() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "one/index.html", "one");
        write(temp.path(), "two/index.html", "two");
        let link = temp.path().join("current");
        symlink("one", &link).unwrap();
        let files = find(&link).unwrap();
        assert!(files.path().ends_with("current"));
        let address = serve(files);
        let site = Site { temp, address };
        assert_eq!(site.says("/"), ok("one"));
        fs::remove_file(&link).unwrap();
        symlink("two", &link).unwrap();
        assert_eq!(site.says("/"), ok("two"));
    }

    #[test]
    fn one_folder_has_one_name() {
        let here = std::env::current_dir().unwrap();
        let src = find(&here.join("src")).unwrap();
        assert_eq!(src.path(), fs::canonicalize(&here).unwrap().join("src"));
        for path in [
            "src",
            "./src",
            "src/",
            "src/.",
            "src/../src",
            "src/pages/..",
        ] {
            assert_eq!(Files::find(path).unwrap(), src, "{path}");
        }
        assert_eq!(Files::find(".").unwrap(), find(&here).unwrap());

        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "real/dist/a.txt", "text");
        symlink("real", temp.path().join("link")).unwrap();
        let through = |parent: &str| find(&temp.path().join(parent).join("dist")).unwrap();
        assert_eq!(through("link"), through("real"));
        // on a disk that doesn't tell capitals apart
        if let Ok(loud) = find(&temp.path().join("real/DIST")) {
            assert_eq!(loud, through("real"));
        }
    }

    #[test]
    fn what_should_not_be_public_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "a.txt", "text");
        write(temp.path(), "new\nline/a.txt", "text");
        symlink("/", temp.path().join("root")).unwrap();
        assert!(find(&temp.path().join("a.txt")).is_ok());
        for name in ["nowhere", "nowhere/dist", "a.txt/dist", "new\nline", "root"] {
            let refused = find(&temp.path().join(name));
            assert!(refused.is_err(), "{name:?}: {refused:?}");
        }
        for path in ["", "/", "/dev/null"] {
            assert!(Files::find(path).is_err(), "{path:?}");
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        for folder in home.ancestors() {
            assert!(find(folder).is_err(), "{folder:?}");
        }
        if cfg!(target_os = "macos") {
            for folder in ["/System", "/System/Volumes", "/System/Volumes/Data"] {
                assert!(Files::find(folder).is_err(), "{folder}");
            }
        }
    }

    #[test]
    fn a_path_is_parsed_without_a_look_at_the_disk() {
        let parse = |text: &str| serde_json::from_value::<Files>(text.into());
        for path in ["/nowhere/at all", "/", &format!("/{}", "x".repeat(4095))] {
            let files = parse(path).unwrap();
            assert_eq!(files.to_string(), *path);
            assert_eq!(serde_json::to_value(&files).unwrap(), *path);
        }
        for path in [
            "",
            "dist",
            "./dist",
            "/a\nb",
            "/a\0b",
            &format!("/{}", "x".repeat(4096)),
        ] {
            assert!(parse(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn a_front_page_is_known_before_the_bridge_opens() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "with/index.html", "front");
        write(temp.path(), "without/a.txt", "text");
        let has = |name: &str| find(&temp.path().join(name)).unwrap().has_front_page();
        assert!(has("with"));
        assert!(has("without/a.txt"));
        assert!(!has("without"));
    }
}
