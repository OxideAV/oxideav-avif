//! Capabilities of the optional external AVIF readers.

use std::process::Command;
use std::sync::OnceLock;

pub fn lists_avif_reader(list: &str) -> bool {
    list.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields
            .next()
            .is_some_and(|name| name.trim_end_matches('*') == "AVIF")
            && fields.nth(1).is_some_and(|mode| mode.starts_with('r'))
    })
}

/// ImageMagick can read PNGs even if it has no AVIF delegate. Only
/// AVIF input operations depend on this check. An unsuccessful probe
/// leaves error handling to the reader invocation.
pub fn magick_reads_avif() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(
        || match Command::new("magick").args(["-list", "format"]).output() {
            Ok(out) if out.status.success() => {
                lists_avif_reader(&String::from_utf8_lossy(&out.stdout))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            _ => true,
        },
    )
}
