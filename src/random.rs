//! Even picks from the system's random source.

/// One of `items`, each as likely as the others.
pub fn pick<T: Copy>(items: &[T]) -> Result<T, String> {
    let len = u32::try_from(items.len()).expect("a short list");
    // numbers past the last whole multiple of the length would favour the first items
    let even = u32::MAX - u32::MAX % len;
    loop {
        let number = getrandom::u32()
            .map_err(|error| format!("the system has no random numbers: {error}"))?;
        if number < even {
            return Ok(items[(number % len) as usize]);
        }
    }
}

/// `count` letters of `alphabet`.
pub fn letters(alphabet: &[u8], count: usize) -> Result<String, String> {
    (0..count).map(|_| pick(alphabet).map(char::from)).collect()
}
