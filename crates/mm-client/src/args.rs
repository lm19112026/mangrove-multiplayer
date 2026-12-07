//! The `MANGROVE_MP` args: `server=host:port;name=alice;scan=position`.
//! Unknown keys are errors the caller logs once.

/// The parsed client args.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Args {
    /// `host:port` of the server; `None` when no `server=` key was given.
    pub server: Option<String>,
    /// The player name shown to the others; defaults to `player`.
    pub name: String,
    /// The scan mode (+); `None` when no `scan=` key was given.
    pub scan: Option<String>,
    /// the simulated link (`link=<latency>/<jitter>/<loss>`); `None`
    /// connects directly (no proxy in front of the connection).
    pub link: Option<mm_net::sim::LinkProfile>,
    /// the registration routine's RVA (`native_rva=<hex>`);
    /// `None` when no such key was given.
    pub native_rva: Option<u32>,
    /// the copy length the detour takes (`native_len=<n>`);
    /// ends on an instruction boundary (find-natives computes it).
    pub native_len: usize,
    /// the bytes expected at the site
    /// (`native_expect=<hex bytes, space-separated>`); empty skips the
    /// byte check.
    pub native_expect: Vec<u8>,
    /// `console=<host:port>`: mirror the log to an `mm-console` window
    /// (`MM_CONSOLE` is the env alternative); `None` leaves it off.
    pub console: Option<String>,
}

impl Args {
    /// The name for a `Hello`, never empty.
    pub fn name_or_default(&self) -> &str {
        if self.name.is_empty() {
            "player"
        } else {
            &self.name
        }
    }
}

/// `100/20/0.02` — one-way latency ms, jitter ms, loss 0.0..=1.0.
/// `None` when the shape or a value is wrong (the key lands in `unknown`).
fn parse_link(value: &str) -> Option<mm_net::sim::LinkProfile> {
    let mut parts = value.trim().split('/');
    let latency_ms = parts.next()?.trim().parse().ok()?;
    let jitter_ms = parts.next()?.trim().parse().ok()?;
    let loss: f32 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || !(0.0..=1.0).contains(&loss) {
        return None;
    }
    Some(mm_net::sim::LinkProfile {
        latency_ms,
        jitter_ms,
        loss,
    })
}

/// Parses the args text. Returns the args and every unknown segment (with or
/// without a `=`), in order.
pub fn parse(text: &str) -> (Args, Vec<String>) {
    let mut args = Args::default();
    let mut unknown = Vec::new();
    for seg in text.split(';') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let Some((key, value)) = seg.split_once('=') else {
            unknown.push(seg.to_string());
            continue;
        };
        match key.trim() {
            "server" => {
                let value = value.trim();
                args.server = if value.is_empty() {
                    None
                } else {
                    Some(value.to_string())
                };
            }
            "console" => {
                let value = value.trim();
                args.console = if value.is_empty() {
                    None
                } else {
                    Some(value.to_string())
                };
            }
            "name" => args.name = value.trim().to_string(),
            "scan" => {
                let value = value.trim();
                args.scan = if value.is_empty() {
                    None
                } else {
                    Some(value.to_string())
                };
            }
            // the simulated link (`link=<latency>/<jitter>/<loss>`).
            "link" => match parse_link(value) {
                Some(profile) => args.link = Some(profile),
                None => unknown.push(key.to_string()),
            },
            // the detour keys. A malformed value lands in
            // `unknown` (the error path mm_init already logs).
            "native_rva" => match u32::from_str_radix(value.trim(), 16) {
                Ok(rva) => args.native_rva = Some(rva),
                Err(_) => unknown.push(key.to_string()),
            },
            "native_len" => match value.trim().parse::<usize>() {
                Ok(len) => args.native_len = len,
                Err(_) => unknown.push(key.to_string()),
            },
            "native_expect" => {
                for tok in value.split_whitespace() {
                    match u8::from_str_radix(tok, 16) {
                        Ok(byte) => args.native_expect.push(byte),
                        Err(_) => unknown.push(key.to_string()),
                    }
                }
            }
            other => unknown.push(other.to_string()),
        }
    }
    (args, unknown)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_keys() {
        let (args, unknown) = parse("server=192.0.2.20:30120;name=alice;scan=position");
        assert!(unknown.is_empty());
        assert_eq!(args.server.as_deref(), Some("192.0.2.20:30120"), "server");
        assert_eq!(args.name, "alice");
        assert_eq!(args.scan.as_deref(), Some("position"));
    }

    #[test]
    fn defaults_and_empty_segments() {
        let (args, unknown) = parse(";name=;;");
        assert!(unknown.is_empty());
        assert_eq!(args.server, None);
        // `name=` stores the empty string; the display name falls back.
        assert_eq!(args.name, "");
        assert_eq!(args.name_or_default(), "player");
    }

    #[test]
    fn unknown_keys_are_reported() {
        let (args, unknown) = parse("server=:1;colour=red;junk");
        assert_eq!(unknown, vec!["colour".to_string(), "junk".to_string()]);
        // ":1" is stored as given; mm_init is what rejects it as an address.
        assert_eq!(args.server.as_deref(), Some(":1"));
        // No name key: the default is empty; the display name falls back.
        assert_eq!(args.name, "");
        assert_eq!(args.name_or_default(), "player");
    }

    #[test]
    fn empty_text() {
        let (args, unknown) = parse("");
        assert!(unknown.is_empty());
        assert_eq!(args, Args::default());
        assert_eq!(args.name_or_default(), "player");
    }

    /// the detour keys parse (hex rva, decimal len, space-
    /// separated hex bytes); malformed values land in `unknown`.
    #[test]
    fn parses_native_keys() {
        let (args, unknown) = parse("native_rva=1000;native_len=8;native_expect=11 22 33 44");
        assert!(unknown.is_empty());
        assert_eq!(args.native_rva, Some(0x1000));
        assert_eq!(args.native_len, 8);
        assert_eq!(args.native_expect, vec![0x11, 0x22, 0x33, 0x44]);
        let (_, unknown) = parse("native_rva=zz;native_len=8;x;native_expect=4g");
        assert_eq!(
            unknown,
            vec![
                "native_rva".to_string(),
                "x".to_string(),
                "native_expect".to_string()
            ]
        );
    }

    /// `link=100/20/0.02` parses into the link profile; a wrong
    /// component count, a non-numeric value or a loss outside 0..=1 lands
    /// in `unknown`.
    #[test]
    fn parses_link() {
        let (args, unknown) = parse("server=:1;link=100/20/0.02");
        assert!(unknown.is_empty());
        let link = args.link.expect("the link key");
        assert_eq!(link.latency_ms, 100);
        assert_eq!(link.jitter_ms, 20);
        assert!((link.loss - 0.02).abs() < 1e-6);
        // Zero is a valid (near-direct) profile.
        let (args, unknown) = parse("link=0/0/0");
        assert!(unknown.is_empty());
        assert_eq!(
            args.link,
            Some(mm_net::sim::LinkProfile {
                latency_ms: 0,
                jitter_ms: 0,
                loss: 0.0
            })
        );
        for bad in [
            "link=100/20",
            "link=100/20/0.02/9",
            "link=a/b/c",
            "link=100/20/2",
        ] {
            let (_, unknown) = parse(bad);
            assert_eq!(unknown, vec!["link".to_string()], "{bad}");
        }
        // No link key: the client connects directly.
        let (args, unknown) = parse("server=:1");
        assert!(unknown.is_empty());
        assert_eq!(args.link, None);
    }
}
