//! Bridges on loopback, with a real keeper, proxy, relay and command.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{
    Answer, Kind, Said, Service, TAILNET_ZONE, Tunnel, World, ZONE, processes, signal, upstreamer,
    within,
};
use rustix::process::Signal;
use serde_json::json;

const HTML: &str = "Accept: text/html,*/*";

#[test]
fn an_open_port_answers_at_its_public_address() {
    let world = World::start();
    let service = Service::start();
    let said = world.bifrost(&["open", &service.port.to_string()]);
    assert!(said.ok, "{}", said.err);
    let host = said.host();
    let name = host.strip_suffix(&format!(".{ZONE}")).unwrap();
    assert!(said.err.contains("open until "), "{}", said.err);
    assert!(said.err.contains(&format!("`bifrost close {name}`")));

    let answer = world.get(&host);
    assert_eq!(
        (answer.status, answer.body),
        (200, format!("/page of {host}"))
    );
    assert!(
        answer
            .headers
            .contains(&"x-robots-tag: noindex, nofollow".to_owned())
    );

    let list = world.bifrost(&["ls"]);
    assert!(
        list.out.contains(name) && list.out.contains("47h"),
        "{}",
        list.out
    );

    let closed = world.bifrost(&["close", &format!("https://{host}/page")]);
    assert!(closed.ok, "{}", closed.err);
    assert_eq!(world.get(&host).status, 404);
    assert!(within(8, || world.relays().is_empty()));
    let list = world.bifrost(&["ls"]);
    assert!(list.ok && list.out.is_empty() && !list.err.is_empty());
}

#[test]
fn the_keepers_own_name_and_unknown_ones_have_a_page_and_a_text() {
    let world = World::start();
    for (label, status) in [("bifrost", 200), ("nobody", 404)] {
        let host = format!("{label}.{ZONE}");
        let page = world.get_as(&host, "192.0.2.1", &[HTML]);
        assert_eq!(page.status, status);
        assert!(
            page.body.to_lowercase().contains("<!doctype html"),
            "{}",
            page.body
        );
        assert!(!page.body.contains("{{"));
        let text = world.get(&host);
        assert_eq!(text.status, status);
        assert!(
            !text.body.contains('<') && !text.body.is_empty(),
            "{}",
            text.body
        );
    }
}

#[test]
fn the_relay_holds_no_file_of_the_command_that_started_it() {
    let world = World::start();
    let service = Service::start();
    let script = r#"exec 3>&1; "$0" open "$1""#;
    let command = world.command(&[]);
    let mut shell = std::process::Command::new("/bin/sh");
    shell
        .args(["-c", script])
        .arg(command.get_program())
        .arg(service.port.to_string())
        .envs(
            command
                .get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .env_remove("BIFROST_URL");
    // the output ends once nobody has the pipe open, as stdout, stderr or file 3
    let said = Said::from(shell.output().unwrap());
    assert!(said.ok, "{}", said.err);
    assert_eq!(world.relays().len(), 1);
    assert_eq!(world.get(&said.host()).status, 200);
}

#[test]
fn a_service_on_ipv6_loopback_alone_is_reached() {
    let world = World::start();
    let service = Service::on("[::1]:0", Kind::Plain);
    let host = world.open(service.port, &[]);
    assert_eq!(world.get(&host).status, 200);
}

/// A folder with a small site, below the world's own.
fn site(world: &World) -> std::path::PathBuf {
    let site = world.path("site");
    std::fs::create_dir_all(site.join("assets")).unwrap();
    for (name, text) in [
        ("index.html", "<h1>front</h1>"),
        ("about.html", "about"),
        ("assets/app.js", "0123456789"),
        (".env", "secret"),
    ] {
        std::fs::write(site.join(name), text).unwrap();
    }
    std::fs::canonicalize(site).unwrap()
}

#[test]
fn a_folder_answers_without_a_service() {
    let world = World::start();
    let site = site(&world);
    let opened = |what: &str| {
        let said = world
            .command(&["open", what])
            .current_dir(world.path("."))
            .output();
        let said = Said::from(said.unwrap());
        assert!(said.ok, "{}", said.err);
        said.host()
    };
    let host = opened("site");
    let ask = |path: &str, headers: &[&str]| {
        world.ask_as(&host, "192.0.2.1", &format!("GET {path}"), headers, "")
    };
    let front = ask("/", &[]);
    assert_eq!((front.status, &*front.body), (200, "<h1>front</h1>"));
    assert_eq!(
        front.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(ask("/about", &[]).body, "about");
    for path in ["/.env", "/assets", "/assets/", "/no"] {
        let answer = ask(path, &[]);
        assert_eq!(answer.status, 404, "{path}");
        assert!(!answer.body.contains("secret"));
    }

    // what browsers ask of media and of files they have already, through the proxy
    let part = ask("/assets/app.js", &["Range: bytes=2-4"]);
    assert_eq!((part.status, &*part.body), (206, "234"));
    let tag = part.header("etag").unwrap().to_owned();
    let known = ask("/assets/app.js", &[&format!("If-None-Match: {tag}")]);
    assert_eq!((known.status, &*known.body), (304, ""));

    let list = world.bifrost(&["ls"]).out;
    assert!(list.contains(site.to_str().unwrap()), "{list}");
    let relays = world.relays();
    for same in ["./site/", site.to_str().unwrap()] {
        assert_eq!(opened(same), host, "{same}");
    }
    assert!(within(5, || world.relays() == relays));

    // a build that starts from nothing shows on the next reload
    std::fs::remove_dir_all(&site).unwrap();
    assert_eq!(ask("/", &[]).status, 404);
    std::fs::create_dir(&site).unwrap();
    std::fs::write(site.join("index.html"), "rebuilt").unwrap();
    assert_eq!(ask("/", &[]).body, "rebuilt");

    assert!(world.bifrost(&["close", &host]).ok);
    assert_eq!(ask("/", &[]).status, 404);
    assert!(within(8, || world.relays().is_empty()));
}

#[test]
fn many_slow_downloads_leave_room_for_others() {
    let world = World::start();
    let site = site(&world);
    let film = std::fs::File::create(site.join("film.mp4")).unwrap();
    film.set_len(64 << 20).unwrap();
    // a system that lets a process start with few files, and raise that itself
    let open = world.command(&["open", site.to_str().unwrap()]);
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "ulimit -Sn 40 && exec \"$0\" \"$@\""])
        .arg(open.get_program())
        .args(open.get_args())
        .env_remove("BIFROST_URL")
        .envs(
            open.get_envs()
                .filter_map(|(name, value)| Some((name, value?))),
        );
    let said = Said::from(limited.output().unwrap());
    assert!(said.ok, "{}", said.err);
    let host = said.host();
    let slow = || {
        let mut stream = TcpStream::connect(world.proxy).unwrap();
        let patience = Some(Duration::from_secs(10));
        stream.set_read_timeout(patience).unwrap();
        write!(stream, "GET /film.mp4 HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut start = [0; 12];
        stream.read_exact(&mut start).unwrap();
        assert_eq!(&start, b"HTTP/1.1 200");
        stream
    };
    let downloads: Vec<TcpStream> = (0..30).map(|_| slow()).collect();
    let about = world.ask_as(&host, "192.0.2.1", "GET /about", &[], "");
    assert_eq!((about.status, &*about.body), (200, "about"));
    drop(downloads);
}

#[test]
fn a_single_file_answers_alone_and_behind_a_password() {
    let world = World::start();
    let site = site(&world);
    let about = site.join("about.html");
    let said = world.bifrost(&["open", about.to_str().unwrap(), "--password"]);
    let (host, password) = (said.host(), said.password());
    assert_eq!(world.get(&host).status, 401);
    let encoded = base64(&format!("bifrost:{password}"));
    let login = format!("Authorization: Basic {encoded}");
    let ask = |path: &str| {
        let what = format!("GET {path}");
        world.ask_as(&host, "192.0.2.1", &what, &[&login], "")
    };
    assert_eq!(ask("/").body, "about");
    assert_eq!(ask("/about.html").body, "about");
    assert_eq!(ask("/index.html").status, 404);
}

#[test]
fn what_is_no_port_and_no_file_opens_nothing() {
    let world = World::start();
    std::fs::create_dir(world.path("empty")).unwrap();
    for (what, why) in [
        ("0", "is no port"),
        ("70000", "./70000"),
        ("no/such/folder", "there is nothing at"),
        ("", "there is nothing at"),
        (".", "home folder"),
        ("/", "home folder"),
    ] {
        let mut command = world.command(&["open", what]);
        command
            .current_dir(world.path("."))
            .env("HOME", world.path("empty"));
        let said = Said::from(command.output().unwrap());
        assert!(!said.ok && said.out.is_empty(), "{what}");
        assert!(said.err.contains(why), "{what}: {}", said.err);
    }
    assert!(world.bridges().is_empty());
    let said = world.bifrost(&["open", world.path("empty").to_str().unwrap()]);
    assert!(
        said.ok && said.err.contains("no index.html"),
        "{}",
        said.err
    );
}

#[test]
fn a_password_is_asked_for_and_never_dropped() {
    let world = World::start();
    let service = Service::start();
    let port = service.port.to_string();
    let said = world.bifrost(&["open", &port, "--password"]);
    let (host, password) = (said.host(), said.password());
    let login = |password: &str| {
        let encoded = base64(&format!("bifrost:{password}"));
        let header = format!("Authorization: Basic {encoded}");
        world.get_as(&host, "192.0.2.1", &[&header]).status
    };
    assert_eq!(world.get(&host).status, 401);
    assert_eq!(login("wrong"), 401);
    let again = world.bifrost(&["open", &port]);
    assert_eq!(again.host(), host);
    assert!(!again.err.contains(&password));
    assert_eq!(world.get(&host).status, 401);
    assert_eq!(login(&password), 200);

    let replaced = world.bifrost(&["open", &port, "--password"]).password();
    assert_eq!(login(&password), 401);
    assert_eq!(login(&replaced), 200);
}

/// What a browser has once it was let in.
fn pass(password: &str) -> String {
    format!("Cookie: theme=dark; __Host-bifrost={password}")
}

#[test]
fn a_browser_types_the_password_once() {
    let world = World::start();
    let service = Service::start();
    let port = service.port.to_string();
    let said = world.bifrost(&["open", &port, "--password"]);
    let (host, password) = (said.host(), said.password());

    let asked = world.get_as(&host, "192.0.2.1", &[HTML]);
    assert_eq!(asked.status, 401);
    assert_eq!(asked.header("cache-control"), Some("no-store"));
    assert_eq!(asked.header("www-authenticate"), None, "the browser's own");
    assert!(asked.body.contains("<p>this bridge has a password.</p>"));
    let script = world.get(&host);
    assert!(script.body.starts_with("this bridge has a password: curl"));

    let from = |page: &str| format!("Referer: https://{host}{page}");
    let kind = "Content-Type: application/x-www-form-urlencoded";
    let enter = |password: &str, page: &str| {
        let headers = [HTML, kind, &from(page)];
        let body = format!("password={password}");
        world.ask_as(&host, "192.0.2.1", "POST /.bifrost", &headers, &body)
    };
    let refused = enter("k7Hq-wP2m-xR9d", "/a/page");
    assert_eq!(refused.status, 403);
    assert!(refused.body.contains("<p>that's not it. try again.</p>"));
    assert_eq!(refused.header("set-cookie"), None);

    let let_in = enter(&password, "/a/page?x=1");
    assert_eq!(let_in.status, 303);
    assert_eq!(let_in.header("location"), Some("/a/page?x=1"));
    let cookie = let_in.header("set-cookie").unwrap();
    let expected = format!("__host-bifrost={}; path=/; ", password.to_lowercase());
    assert!(cookie.starts_with(&expected), "{cookie}");
    assert!(cookie.ends_with("; secure; httponly; samesite=lax"));
    // pasted with a line break behind it, on the page a wrong one led to
    let pasted = enter(&format!("{password}%0A"), "/.bifrost");
    assert_eq!(pasted.header("location"), Some("/"));

    // a page of a development server is as many files
    let pass = pass(&password);
    assert!((0..300).all(|_| world.get_as(&host, "192.0.2.1", &[&pass]).status == 200));
    let tunnel = Tunnel::ask(&world, &host, &format!("{pass}\r\n"));
    assert!(tunnel.unwrap().echoes());
    assert!(Tunnel::ask(&world, &host, "").is_none());
}

#[test]
fn a_link_with_the_password_leads_straight_in() {
    let world = World::start();
    let service = Service::start();
    let port = service.port.to_string();
    let said = world.bifrost(&["open", &port, "--password"]);
    let (host, password) = (said.host(), said.password());
    let link = format!("https://{host}/.bifrost/{password}");
    assert!(said.err.contains(&link), "{}", said.err);

    let follow = |rest: &str| {
        let what = format!("GET /.bifrost/{rest}");
        world.ask_as(&host, "192.0.2.1", &what, &[HTML], "")
    };
    for (rest, page) in [
        ("", "/"),
        ("/", "/"),
        ("/a/page?x=1", "/a/page?x=1"),
        ("//evil.example/", "/"),
    ] {
        let let_in = follow(&format!("{password}{rest}"));
        assert_eq!(let_in.status, 303, "{rest}");
        assert_eq!(let_in.header("location"), Some(page), "{rest}");
        assert!(let_in.header("set-cookie").is_some(), "{rest}");
    }
    for (rest, status) in [("", 401), ("k7Hq-wP2m-xR9d", 403), ("k7Hq/page", 403)] {
        let refused = follow(rest);
        assert_eq!(refused.status, status, "{rest}");
        assert_eq!(refused.header("set-cookie"), None, "{rest}");
        assert!(refused.body.contains("<form"), "{rest}");
    }
}

#[test]
fn a_service_gets_its_own_authorization_and_never_the_doors() {
    let world = World::start();
    let (one, two, open) = (Service::start(), Service::start(), Service::start());
    let protected = |service: &Service| {
        let said = world.bifrost(&["open", &service.port.to_string(), "--password"]);
        (said.host(), said.password())
    };
    let (host, password) = protected(&one);
    let (other, _) = protected(&two);
    let get = |host: &str, headers: &[&str]| world.get_as(host, "192.0.2.1", headers);

    let bearer = "Authorization: Bearer mine";
    let pass = pass(&password);
    let crossed = get(&host, &[&pass, bearer]);
    assert_eq!(crossed.body, format!("/page of {host} with Bearer mine"));
    assert_eq!(get(&host, &[bearer]).status, 401);
    let basic = format!("Authorization: Basic {}", base64(&format!("me:{password}")));
    for headers in [&[&*basic][..], &[&*pass, &*basic]] {
        assert_eq!(get(&host, headers).body, format!("/page of {host}"));
    }
    let open = world.open(open.port, &[]);
    let through = get(&open, &[bearer]);
    assert_eq!(through.body, format!("/page of {open} with Bearer mine"));

    // a password opens its own bridge, whatever a visitor says the bridge is
    let name = host.split_once('.').unwrap().0;
    let name = format!("X-Bifrost-Name: {name}");
    for headers in [&[&*pass][..], &[&*pass, &*name], &[&*basic, &*name]] {
        assert_eq!(get(&other, headers).status, 401);
    }
    let what = format!("GET /.bifrost/{password}");
    let link = world.ask_as(&other, "192.0.2.1", &what, &[&name], "");
    assert_eq!(link.status, 403);
}

#[test]
fn a_port_opened_again_keeps_its_address_and_its_relay_while_there_is_one() {
    let world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &[]);
    let relays = world.relays();
    let mut tunnel = Tunnel::open(&world, &host);
    assert_eq!(world.open(service.port, &[]), host);
    assert!(within(5, || world.relays() == relays));
    assert!(tunnel.echoes());

    world.kill_relays();
    assert_eq!(world.get(&host).status, 502);
    assert_eq!(world.open(service.port, &[]), host);
    assert_eq!(world.get(&host).status, 200);
}

#[test]
fn an_old_name_never_leads_to_the_service_that_took_its_relays_port() {
    let world = World::start();
    world.one_relay_port();
    let (old, new) = (Service::start(), Service::start());
    let old_host = world.open(old.port, &[]);
    world.kill_relays();
    let new_host = world.open(new.port, &[]);
    assert_eq!(world.get(&new_host).status, 200);
    assert_eq!(world.get(&old_host).status, 502);
    let gone = world.get_as(&old_host, "192.0.2.1", &[HTML]);
    assert!(gone.status == 502 && gone.body.contains('<'));
    let list = world.bifrost(&["ls"]);
    assert_eq!(list.out.matches("relay is gone").count(), 1, "{}", list.out);
}

#[test]
fn a_silent_relay_is_down_until_it_beats_again() {
    let world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &[]);
    let live = || world.bridges()[0]["live"] == true;
    assert!(live());
    let relay = world.relays()[0];
    signal(relay, Signal::STOP);
    assert!(within(25, || !live()));
    // the kernel still accepts for the stopped relay, so an answer means nobody connected to it.
    // the proxy hears a moment after the api that the relay is down
    assert!(within(10, || world.status_soon(&host) == Some(502)));
    signal(relay, Signal::CONT);
    assert!(within(10, || world.get(&host).status == 200));
}

#[test]
fn closing_cuts_the_connections_that_are_open() {
    let world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &["--name", "socket"]);
    let mut tunnel = Tunnel::open(&world, &host);
    assert!(tunnel.echoes());
    assert!(world.bifrost(&["close", "socket"]).ok);
    let cut = tunnel.cut_after();
    assert!(cut < Duration::from_secs(8), "{cut:?}");
}

#[test]
fn an_open_connection_outlives_other_changes_and_holds_no_stop() {
    let mut world = World::start();
    let (service, other) = (Service::start(), Service::start());
    let host = world.open(service.port, &[]);
    let mut tunnel = Tunnel::open(&world, &host);
    world.open(other.port, &[]);
    std::thread::sleep(Duration::from_secs(2));
    assert!(tunnel.echoes());

    let start = Instant::now();
    assert!(world.stop_keeper());
    let took = start.elapsed();
    assert!(took < Duration::from_millis(2500), "{took:?}");
}

#[test]
fn a_bridge_ends_when_its_time_is_over() {
    let world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &["--for", "2s"]);
    assert_eq!(world.get(&host).status, 200);
    let mut tunnel = Tunnel::open(&world, &host);
    assert!(tunnel.echoes());
    let cut = tunnel.cut_after();
    assert!(cut < Duration::from_secs(4), "{cut:?}");
    assert!(within(2, || world.get(&host).status == 404));
    assert!(world.bridges().is_empty());
    assert!(within(2, || world.relays().is_empty()));

    let refused = world.bifrost(&["open", &service.port.to_string(), "--for", "49h"]);
    assert!(!refused.ok && refused.out.is_empty());
    assert!(refused.err.starts_with("bifrost: ") && refused.err.contains("48h"));
    assert!(within(2, || world.relays().is_empty()));
}

#[test]
fn extending_moves_the_end() {
    let world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &["--name", "longer", "--for", "3s"]);
    let said = world.bifrost(&["extend", &format!("https://{host}"), "--for", "1h"]);
    assert!(said.ok, "{}", said.err);
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(world.get(&host).status, 200);
    assert!(world.bifrost(&["ls"]).out.contains("59m"));
}

#[test]
fn a_bridge_for_ever_is_open_until_it_is_closed_where_the_keeper_allows_it() {
    let world = World::start();
    let service = Service::start();
    let port = service.port.to_string();
    let refused = world.bifrost(&["open", &port, "--for", "ever"]);
    assert!(
        !refused.ok && refused.err.contains("48h") && refused.err.contains("--max"),
        "{}",
        refused.err
    );
    assert!(world.bridges().is_empty());

    let mut world = World::with(&["--max", "ever"], upstreamer());
    let said = world.bifrost(&["open", &port, "--name", "stays"]);
    assert!(said.ok, "{}", said.err);
    assert!(world.bifrost(&["ls"]).out.contains("47h"));

    let extended = world.bifrost(&["extend", "stays", "--for", "ever"]);
    assert!(
        extended.err.contains("until it's closed"),
        "{}",
        extended.err
    );
    let left = |world: &World| {
        let list = world.bifrost(&["ls"]).out;
        let line = list.lines().nth(1).unwrap().to_owned();
        line.split_whitespace().nth(2).unwrap().to_owned()
    };
    assert_eq!(left(&world), "ever");
    // the relay takes the new end, and so does a keeper that reads its bridges back
    std::thread::sleep(Duration::from_secs(6));
    assert!(world.stop_keeper());
    world.start_keeper();
    assert_eq!(left(&world), "ever");
    assert_eq!(world.get(&said.host()).status, 200);
    assert_eq!(world.relays().len(), 1);

    let again = world.bifrost(&["open", &port]);
    assert!(
        again.err.contains("open until `bifrost close stays`"),
        "{}",
        again.err
    );
    assert!(world.bifrost(&["close", "stays"]).ok);
    assert!(within(8, || world.relays().is_empty()));
}

#[test]
fn bridges_outlive_a_restart_of_the_keeper() {
    let mut world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &[]);
    assert!(world.stop_keeper());
    let config = world.path("run/upstreamer.json").display().to_string();
    let proxies = || {
        processes()
            .iter()
            .filter(|(_, line)| line.contains(&config))
            .count()
    };
    assert_eq!(proxies(), 0);
    world.start_keeper();
    assert_eq!(world.get(&host).status, 200);
    assert_eq!(proxies(), 1);
    // the relay found the keeper again, and hears from it that the bridge closed
    assert!(world.bifrost(&["close", &host]).ok);
    assert!(within(12, || world.relays().is_empty()));
}

#[test]
fn a_service_that_knows_localhost_alone_gets_that_host() {
    let world = World::start();
    let service = Service::on("127.0.0.1:0", Kind::Picky);
    let port = service.port.to_string();
    let said = world.bifrost(&["open", &port]);
    assert!(
        said.err.contains("only answers to localhost"),
        "{}",
        said.err
    );
    let answer = world.get(&said.host());
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, format!("/page of localhost:{port}"));

    let public = world.bifrost(&["open", &port, "--host-header", "public"]);
    assert_eq!(world.get(&public.host()).status, 403);
}

#[test]
fn nothing_opens_without_a_service_or_a_keeper() {
    let world = World::start();
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let said = world.bifrost(&["open", &port.to_string()]);
    assert!(!said.ok && said.out.is_empty());
    assert!(
        said.err
            .contains(&format!("nothing answers on port {port}"))
    );

    let service = Service::start();
    let nobody = format!("http://127.0.0.1:{port}");
    let mut command = world.command(&["open", &service.port.to_string()]);
    let said = Said::from(command.env("BIFROST_URL", &nobody).output().unwrap());
    assert!(!said.ok && said.err.contains(&nobody), "{}", said.err);
    assert!(world.bridges().is_empty());
}

#[test]
fn callers_that_are_not_let_in_are_refused() {
    let world = World::start();
    let ask = json!({"port": 1, "relay": 1, "password": false, "host": "public"}).to_string();
    let api = world.api.to_string();
    let json = "application/json";
    let post = |host: &str, kind: &str| {
        let answer = world.call_as("POST", "/api/bridges", host, kind, &ask);
        answer.unwrap()
    };
    // let in, and refused only as no relay is there
    assert_eq!(post(&api, json).status, 422);

    // what the page of another site can send
    for kind in ["application/x-www-form-urlencoded", "text/plain"] {
        assert_eq!(post(&api, kind).status, 415, "{kind}");
    }
    for host in ["evil.example.com", "evil:45733"] {
        assert_eq!(post(host, json).status, 403, "{host}");
    }
    let health = |host: &str| {
        let answer = world.call_as("GET", "/healthz", host, json, "");
        answer.unwrap().status
    };
    assert_eq!(health("evil.example.com"), 403);
    assert_eq!(health("oracle.tail0000.ts.net:45733"), 200);
    let answer = world.call("GET", "/api/about", None).unwrap();
    assert!(
        !answer
            .headers
            .iter()
            .any(|line| line.starts_with("access-control"))
    );

    let refusal = |status: u16, reason: &str| {
        let answer = world.call("GET", "/api/bridges", None).unwrap();
        assert_eq!(answer.status, status);
        assert!(answer.body.contains(reason), "{}", answer.body);
    };
    world.tailscaled.knows("printer", &["tag:iot"], &[]);
    refusal(403, "printer");
    world.tailscaled.answers(404, "no match");
    refusal(403, "tailscale knows no machine");
    world.tailscaled.answers(500, "broken");
    refusal(503, "tailscaled");
}

#[test]
fn a_relay_the_keeper_cannot_reach_changes_nothing() {
    let world = World::start();
    let ask = json!({
        "port": 3000, "relay": world.api.port() + 5, "password": false, "host": "public",
    });
    let answer = world.call("POST", "/api/bridges", Some(ask)).unwrap();
    assert_eq!(answer.status, 422);
    assert!(answer.body.contains("the keeper can't reach laptop on tcp"));
    assert!(world.bridges().is_empty());
}

#[test]
fn a_field_the_keeper_does_not_know_opens_nothing() {
    let world = World::start();
    let service = Service::start();
    let ask = json!({
        "port": service.port, "relay": service.port, "password": false, "host": "public",
        "onyl": {"tailnet": true, "lan": false, "ranges": []},
    });
    let relay = service.port;
    let place = json!({"relay": relay, "password": false, "host": "public"});
    let both = json!({
        "port": service.port, "files": "/srv", "relay": relay, "password": false, "host": "public",
    });
    let relative = json!({
        "files": "srv", "relay": relay, "password": false, "host": "public",
    });
    for ask in [ask, place, both, relative] {
        let answer = world.call("POST", "/api/bridges", Some(ask)).unwrap();
        assert_eq!(answer.status, 422, "{}", answer.body);
    }
    assert!(world.bridges().is_empty());
}

#[test]
fn a_name_belongs_to_one_port_of_one_machine() {
    let world = World::start();
    let (one, other) = (Service::start(), Service::start());
    let host = world.open(one.port, &["--name", "plantao"]);
    assert_eq!(host, format!("plantao.{ZONE}"));
    let taken = world.bifrost(&["open", &other.port.to_string(), "--name", "plantao"]);
    assert!(!taken.ok);
    assert!(
        taken.err.contains(&format!("port {} of laptop", one.port)),
        "{}",
        taken.err
    );

    // any machine lists and closes every bridge
    world.tailscaled.knows("desktop", &["tag:fleet"], &[]);
    let same_port = world.bifrost(&["open", &one.port.to_string(), "--name", "plantao"]);
    assert!(!same_port.ok, "{}", same_port.err);
    assert!(world.bifrost(&["ls"]).out.is_empty());
    let all = world.bifrost(&["ls", "--all"]).out;
    assert!(all.contains("MACHINE") && all.contains("laptop"), "{all}");
    assert!(world.bifrost(&["close", "plantao"]).ok);
    assert_eq!(world.get(&host).status, 404);
}

#[test]
fn waiting_holds_the_bridge_until_a_signal() {
    let world = World::start();
    let service = Service::start();
    let mut waiting = world
        .command(&["open", &service.port.to_string(), "--wait"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut url = String::new();
    BufReader::new(waiting.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    let host = url.trim_end().strip_prefix("https://").unwrap();
    assert_eq!(world.get(host).status, 200);
    signal(waiting.id(), Signal::TERM);
    assert!(waiting.wait().unwrap().success());
    assert_eq!(world.get(host).status, 404);
    assert!(world.bridges().is_empty());
}

#[test]
fn logs_show_the_requests_of_one_bridge_until_it_closes() {
    let world = World::with_tailnet_zone();
    let service = Service::start();
    let host = world.open(
        service.port,
        &["--name", "watched", "--only", "203.0.113.7"],
    );
    let inner = format!("watched.{TAILNET_ZONE}");
    let logs = world
        .command(&["logs", &inner])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(world.get_as(&host, "203.0.113.7", &[]).status, 200);
    assert_eq!(world.get_as(&inner, "192.0.2.44", &[]).status, 404);
    world.get(&format!("bifrost.{ZONE}"));
    std::thread::sleep(Duration::from_secs(3));
    assert!(world.bifrost(&["close", "watched"]).ok);
    let said = Said::from(logs.wait_with_output().unwrap());
    assert!(said.ok, "{}", said.err);
    let mut lines: Vec<&str> = said.out.lines().collect();
    lines.sort_by_key(|line| !line.contains("  200  "));
    assert_eq!(lines.len(), 2, "{}", said.out);
    assert!(lines[0].contains("  200  GET  /page  ") && lines[0].ends_with("  203.0.113.7"));
    assert!(lines[1].contains("  404  GET  /page  ") && lines[1].ends_with("  192.0.2.44"));
}

#[test]
fn the_doctor_names_the_step_that_fails() {
    let mut world = World::with_tailnet_zone();
    let failed = |world: &World| -> Vec<String> {
        let said = world.bifrost(&["doctor"]);
        assert!(!said.ok);
        let lines = said.out.lines().filter(|line| line.starts_with("failed"));
        lines.map(str::to_owned).collect()
    };
    // names under .invalid never resolve, so the last steps fail and the ones before hold
    let steps = failed(&world);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(steps[0].contains(&format!("https://bifrost.{ZONE}/")));
    assert!(steps[1].contains(&format!("https://bifrost.{TAILNET_ZONE}/")));

    world.tailscaled.knows("printer", &["tag:iot"], &[]);
    let steps = failed(&world);
    assert!(
        steps.len() == 1 && steps[0].starts_with("failed  access: "),
        "{steps:?}"
    );

    world.stop_keeper();
    let steps = failed(&world);
    assert!(
        steps.len() == 1 && steps[0].starts_with("failed  keeper: "),
        "{steps:?}"
    );

    std::fs::write(world.path("config/bifrost/config.toml"), "ulr = 1").unwrap();
    let steps = failed(&world);
    assert!(
        steps.len() == 1 && steps[0].starts_with("failed  config: "),
        "{steps:?}"
    );
}

#[test]
fn a_ledger_that_does_not_parse_stops_the_start_and_is_left_alone() {
    let mut world = World::start();
    assert!(world.stop_keeper());
    let ledger = world.path("state/bridges.json");
    std::fs::write(&ledger, "{\"bridges\": [").unwrap();
    let said = Said::from(world.keeper().output().unwrap());
    assert!(!said.ok);
    assert!(said.err.contains("bridges.json"), "{}", said.err);
    assert_eq!(std::fs::read_to_string(&ledger).unwrap(), "{\"bridges\": [");
}

#[test]
fn the_keeper_ends_with_its_proxy_and_shares_no_address_with_another() {
    let mut world = World::start();
    let config = world.path("run/upstreamer.json").display().to_string();
    let run = processes().into_iter().find(|(_, line)| {
        line.contains(&config) && line.starts_with(upstreamer().to_str().unwrap())
    });
    signal(run.unwrap().0, Signal::KILL);
    assert!(!world.keeper_ends());

    let other = std::net::TcpListener::bind(world.proxy).unwrap();
    let said = Said::from(world.keeper().output().unwrap());
    assert!(!said.ok);
    assert!(said.err.contains(&world.proxy.to_string()), "{}", said.err);
    drop(other);
}

#[test]
fn a_keeper_whose_proxy_takes_no_changes_ends() {
    let mut world = World::start();
    let (service, other) = (Service::start(), Service::start());
    let kept = world.open(service.port, &[]);
    std::fs::remove_file(world.path("run/reload")).unwrap();
    let failed = world.bifrost(&["open", &other.port.to_string()]);
    assert!(
        !failed.ok && failed.err.contains("did not take the change"),
        "{}",
        failed.err
    );
    assert!(!world.keeper_ends());

    world.start_keeper();
    assert_eq!(world.bridges().len(), 1);
    assert_eq!(world.get(&kept).status, 200);
    assert!(world.bifrost(&["open", &other.port.to_string()]).ok);
}

#[test]
fn a_change_the_proxy_refuses_is_undone() {
    let dir = tempfile::tempdir().unwrap();
    let (program, broken) = (dir.path().join("upstreamer"), dir.path().join("broken"));
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = reload ] && [ -e '{}' ]; then echo 'no such luck' >&2; exit 1; \
         fi\nexec '{}' \"$@\"\n",
        broken.display(),
        upstreamer().display()
    );
    std::fs::write(&program, script).unwrap();
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&program, executable).unwrap();
    let world = World::with(&[], program);
    let service = Service::start();
    let kept = world.open(service.port, &[]);

    let ledger = || std::fs::read_to_string(world.path("state/bridges.json")).unwrap();
    let before = ledger();
    std::fs::write(&broken, "").unwrap();
    let other = Service::start();
    let refused = world.bifrost(&["open", &other.port.to_string()]);
    assert!(
        !refused.ok && refused.err.contains("no such luck"),
        "{}",
        refused.err
    );
    assert!(!world.bifrost(&["close", &kept]).ok);
    assert_eq!(world.bridges().len(), 1);
    assert_eq!(ledger(), before);
    assert_eq!(world.get(&kept).status, 200);
    assert!(within(2, || world.relays().len() == 1));

    std::fs::remove_file(&broken).unwrap();
    assert!(world.bifrost(&["close", &kept]).ok);
    assert_eq!(world.get(&kept).status, 404);
}

/// Whether `host` answers a visitor at `ip` exactly as a name nobody opened does, to a client
/// that takes html and to one that does not.
fn looks_unopened(world: &World, host: &str, ip: &str) {
    let zone = host.split_once('.').unwrap().1;
    let nobody = format!("nobody.{zone}");
    for headers in [&[][..], &[HTML][..]] {
        let expected: Answer = world.get_as(&nobody, ip, headers);
        assert_eq!(expected.status, 404);
        assert_eq!(world.get_as(host, ip, headers), expected, "{host} for {ip}");
        let door = world.ask_as(host, ip, "GET /.bifrost", headers, "");
        assert_eq!(door, expected, "the door of {host} for {ip}");
    }
}

#[test]
fn an_outsider_cannot_tell_a_bridge_from_a_name_nobody_opened() {
    let world = World::start();
    world.one_relay_port();
    let service = Service::start();
    let port = service.port.to_string();
    let only = ["--only", "203.0.113.0/24", "--only", "2001:db8:1::/48"];
    let host = world.open(service.port, &only);
    for ip in [
        "203.0.113.0",
        "203.0.113.255",
        "2001:db8:1::",
        "2001:db8:1:2::3",
    ] {
        assert_eq!(world.get_as(&host, ip, &[]).status, 200, "{ip}");
    }
    let outsiders = ["203.0.112.255", "192.0.2.1", "2001:db8:2::1", "100.64.0.9"];
    for ip in outsiders {
        looks_unopened(&world, &host, ip);
    }
    let list = world.bifrost(&["ls"]).out;
    assert!(list.contains("203.0.113.0/24, 2001:db8:1::/48"), "{list}");

    // a password on top asks insiders alone
    world.kill_relays();
    let said = world.bifrost(&["open", &port, "--password"]);
    assert!(said.err.contains("nobody else"), "{}", said.err);
    assert_eq!(world.get_as(&host, "203.0.113.7", &[]).status, 401);
    looks_unopened(&world, &host, "192.0.2.2");

    // and so does a relay that is gone
    world.kill_relays();
    let other = Service::start();
    world.open(other.port, &[]);
    assert_eq!(world.get_as(&host, "203.0.113.7", &[]).status, 502);
    looks_unopened(&world, &host, "192.0.2.3");
}

#[test]
fn an_outsider_meets_the_rate_limit_of_a_name_nobody_opened() {
    let world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &["--only", "203.0.113.7"]);
    let first_refusal = |host: &str, ip: &str| {
        (0..60)
            .map(|_| world.get_as(host, ip, &[]))
            .find(|answer| answer.status != 404)
            .map(|answer| (answer.status, answer.body))
    };
    let expected = first_refusal(&format!("nobody.{ZONE}"), "192.0.2.10");
    assert_eq!(expected.as_ref().unwrap().0, 429);
    assert_eq!(first_refusal(&host, "192.0.2.11"), expected);
}

#[test]
fn a_rule_is_kept_until_another_replaces_it() {
    let mut world = World::start();
    let service = Service::start();
    let host = world.open(service.port, &["--only", "203.0.113.7"]);
    let status = |world: &World, ip: &str| world.get_as(&host, ip, &[]).status;
    world.open(service.port, &[]);
    assert_eq!(status(&world, "192.0.2.1"), 404);
    world.stop_keeper();
    world.start_keeper();
    assert_eq!(status(&world, "192.0.2.1"), 404);
    assert_eq!(status(&world, "203.0.113.7"), 200);
    world.open(service.port, &["--only", "192.0.2.1"]);
    assert_eq!(status(&world, "192.0.2.1"), 200);
    assert_eq!(status(&world, "203.0.113.7"), 404);
}

#[test]
fn the_lan_is_where_tailscale_sees_the_machine() {
    let mut world = World::start();
    let service = Service::start();
    let port = service.port.to_string();
    world
        .tailscaled
        .knows("laptop", &["tag:fleet"], &["192.168.1.2:41641"]);
    let refused = world.bifrost(&["open", &port, "--lan"]);
    assert!(!refused.ok && refused.err.contains("public address of laptop's network"));
    assert!(world.bridges().is_empty());

    let seen = |world: &World, endpoints: &[&str]| {
        world.tailscaled.knows("laptop", &["tag:fleet"], endpoints);
    };
    seen(
        &world,
        &[
            "203.0.113.7:41641",
            "[2001:db8:1:2::3]:41641",
            "10.0.0.2:41641",
        ],
    );
    let host = world.open(service.port, &["--lan"]);
    let status = |world: &World, ip: &str| world.get_as(&host, ip, &[]).status;
    assert_eq!(status(&world, "203.0.113.7"), 200);
    assert_eq!(status(&world, "2001:db8:1:2:ffff::1"), 200);
    looks_unopened(&world, &host, "203.0.113.8");
    looks_unopened(&world, &host, "2001:db8:1:3::3");

    seen(&world, &["203.0.113.8:41641"]);
    assert!(within(10, || status(&world, "203.0.113.8") == 200));
    looks_unopened(&world, &host, "203.0.113.7");

    // an answer without an address takes nothing away
    seen(&world, &[]);
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(status(&world, "203.0.113.8"), 200);

    // both the last address and the flag are there after a restart
    world.stop_keeper();
    world.start_keeper();
    assert_eq!(status(&world, "203.0.113.8"), 200);
    seen(&world, &["203.0.113.9:41641"]);
    assert!(within(12, || status(&world, "203.0.113.9") == 200));
    assert!(world.bifrost(&["ls"]).out.contains("  lan  "));
}

#[test]
fn tailnet_devices_cross_in_the_tailnet_zone() {
    let world = World::with_tailnet_zone();
    let service = Service::start();
    let port = service.port.to_string();
    let host = world.open(service.port, &["--name", "inner", "--tailscale"]);
    assert_eq!(host, format!("inner.{TAILNET_ZONE}"));
    for device in ["100.64.0.9", "100.127.255.255", "fd7a:115c:a1e0::9"] {
        assert_eq!(world.get_as(&host, device, &[]).status, 200, "{device}");
    }
    for outsider in ["192.0.2.1", "100.128.0.1"] {
        looks_unopened(&world, &host, outsider);
        looks_unopened(&world, &format!("inner.{ZONE}"), outsider);
    }
    assert_eq!(world.get(&format!("bifrost.{TAILNET_ZONE}")).status, 200);

    let zone = TAILNET_ZONE.strip_suffix(&format!(".{ZONE}")).unwrap();
    let hidden = world.bifrost(&["open", &port, "--name", zone]);
    assert!(!hidden.ok && hidden.err.contains(zone), "{}", hidden.err);

    // together with others it is public, and both addresses are told
    let mixed = world.bifrost(&["open", &port, "--tailscale", "--only", "192.0.2.1"]);
    assert_eq!(mixed.host(), format!("inner.{ZONE}"));
    assert!(
        mixed.err.contains(&format!("https://{host}")),
        "{}",
        mixed.err
    );
    assert_eq!(world.get(&mixed.host()).status, 200);
    assert_eq!(world.get_as(&host, "100.64.0.9", &[]).status, 200);

    // a bridge for everyone answers in both zones too
    let open = Service::start();
    let public = world.open(open.port, &["--name", "outer"]);
    assert_eq!(public, format!("outer.{ZONE}"));
    assert_eq!(world.get(&format!("outer.{TAILNET_ZONE}")).status, 200);
}

#[test]
fn a_keeper_without_a_tailnet_zone_lets_no_bridge_be_for_the_tailnet() {
    let world = World::start();
    let service = Service::start();
    let refused = world.bifrost(&["open", &service.port.to_string(), "--tailscale"]);
    assert!(
        !refused.ok && refused.err.contains("--tailnet-zone"),
        "{}",
        refused.err
    );
    assert!(world.bridges().is_empty());
}

#[test]
fn both_zones_may_be_the_same() {
    let world = World::with(&["--tailnet-zone", ZONE], upstreamer());
    let service = Service::start();
    let host = world.open(service.port, &["--tailscale"]);
    assert!(host.ends_with(ZONE));
    assert_eq!(world.get_as(&host, "100.64.0.9", &[]).status, 200);
    looks_unopened(&world, &host, "192.0.2.1");
}

fn base64(text: &str) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let bits = (0..3).fold(0, |bits, at| {
            bits << 8 | usize::from(chunk.get(at).copied().unwrap_or(0))
        });
        for at in 0..4 {
            encoded.push(match at <= chunk.len() {
                true => char::from(DIGITS[bits >> (18 - 6 * at) & 63]),
                false => '=',
            });
        }
    }
    encoded
}
