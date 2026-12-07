//! The `MM_STATS=1` overlay text: what the run reads
//! from the screen or from the log. Pure formatting; the tick fills the
//! [`StatsView`]. The API table's `overlay_text` takes up to 8 lines (the HUD keeps eight sources).

/// The most lines the overlay may carry (the API's limit).
pub const MAX_LINES: usize = 8;

/// One remote player as the overlay shows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProxyView {
    pub net_id: u16,
    /// Distance between the shown position and the newest authoritative
    /// sample, metres (the buffer delay makes it non-zero by design).
    pub behind_m: f32,
    /// This track's buffer delay and arrival jitter, ms.
    pub delay_ms: f64,
    pub jitter_ms: f64,
}

/// Everything the overlay shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatsView {
    pub rtt_ms: f64,
    /// EWMA of |rtt - previous rtt|, ms.
    pub rtt_jitter_ms: f64,
    /// 0.0..=1.0.
    pub loss: f64,
    pub recv_bps: f64,
    pub sent_bps: f64,
    pub clock_offset_ms: f64,
    /// Position writes above 5 m after a ped's first write.
    pub snaps: u64,
    /// The local player's position (the chain's read), metres.
    pub pos: Option<[f32; 3]>,
    pub proxies: Vec<ProxyView>,
}

/// The `MM_STATS` lines after the status line; at most
/// [`MAX_LINES`] - 1, proxies sorted by net id (the extra ones are
/// summarised in the last line).
pub fn lines(v: &StatsView) -> Vec<String> {
    let mut out = vec![
        format!(
            "net: rtt {:.0} ms (jitter {:.1}) loss {:.1} % in {:.1} kB/s out {:.1} kB/s",
            v.rtt_ms,
            v.rtt_jitter_ms,
            v.loss * 100.0,
            v.recv_bps / 1000.0,
            v.sent_bps / 1000.0
        ),
        format!(
            "clock: offset {:+.1} ms, snaps > 5 m: {}",
            v.clock_offset_ms, v.snaps
        ),
    ];
    out.push(match v.pos {
        Some(p) => format!("pos {:.2} {:.2} {:.2}", p[0], p[1], p[2]),
        None => "pos: no chain yet".to_string(),
    });
    let mut proxies = v.proxies.clone();
    proxies.sort_by_key(|p| p.net_id);
    let room = MAX_LINES - 1 - out.len();
    for p in proxies.iter().take(room) {
        out.push(format!(
            "proxy {}: behind {:.2} m, delay {:.0} ms, jitter {:.1} ms",
            p.net_id, p.behind_m, p.delay_ms, p.jitter_ms
        ));
    }
    if proxies.len() > room {
        // The last line becomes the summary.
        out.pop();
        out.push(format!("... {} more proxies", proxies.len() - room + 1));
    }
    out
}

/// How many chat lines the overlay keeps.
pub const CHAT_LINES: usize = 3;

/// The whole overlay text: the status line, the world state, the newest
/// chat lines, then the stats lines — at most [`MAX_LINES`] lines in all
/// (the stats lines give way first, then chat, never the status).
pub fn compose(status: &str, world: Option<&str>, chat: &[String], stats: &[String]) -> String {
    let mut lines: Vec<String> = vec![status.to_string()];
    lines.extend(world.map(str::to_string));
    let keep = chat.len().saturating_sub(CHAT_LINES);
    lines.extend(chat[keep..].iter().cloned());
    lines.extend(stats.iter().cloned());
    lines.truncate(MAX_LINES);
    lines.join("\n")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn proxy(id: u16) -> ProxyView {
        ProxyView {
            net_id: id,
            behind_m: 0.5,
            delay_ms: 100.0,
            jitter_ms: 2.0,
        }
    }

    #[test]
    fn formats_the_numbers() {
        let v = StatsView {
            rtt_ms: 212.4,
            rtt_jitter_ms: 3.1,
            loss: 0.02,
            recv_bps: 1500.0,
            sent_bps: 800.0,
            clock_offset_ms: -12.0,
            snaps: 3,
            pos: Some([1.0, 2.5, -3.0]),
            proxies: vec![proxy(9), proxy(2)],
        };
        let l = lines(&v);
        assert_eq!(
            l[0],
            "net: rtt 212 ms (jitter 3.1) loss 2.0 % in 1.5 kB/s out 0.8 kB/s"
        );
        assert_eq!(l[1], "clock: offset -12.0 ms, snaps > 5 m: 3");
        assert_eq!(l[2], "pos 1.00 2.50 -3.00");
        // Sorted by net id.
        assert!(l[3].starts_with("proxy 2:"));
        assert!(l[4].starts_with("proxy 9:"));
        assert_eq!(l.len(), 5);
    }

    /// 40 proxies never exceed the API's 16 lines (the status line comes
    /// on top of these, so 15 at most).
    #[test]
    fn never_exceeds_the_line_limit() {
        let v = StatsView {
            proxies: (0..40).map(proxy).collect(),
            ..StatsView::default()
        };
        let l = lines(&v);
        assert_eq!(l.len(), MAX_LINES - 1);
        assert!(l.last().unwrap().starts_with("... "));
        assert!(l.last().unwrap().ends_with("more proxies"));
    }

    /// Status, world and chat always fit; stats fill what is left.
    #[test]
    fn compose_respects_the_budget() {
        let stats: Vec<String> = (0..7).map(|i| format!("s{i}")).collect();
        let chat: Vec<String> = (0..5).map(|i| format!("c{i}")).collect();
        let text = compose("status", Some("12:00"), &chat, &stats);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!(&lines[..2], &["status", "12:00"]);
        // Only the newest three chat lines survive.
        assert_eq!(&lines[2..5], &["c2", "c3", "c4"]);
        assert_eq!(lines[5], "s0");
        assert_eq!(compose("only", None, &[], &[]), "only");
    }
}
