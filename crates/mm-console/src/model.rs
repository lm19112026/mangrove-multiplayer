//! UI-free data model: entries, filter, store, formatting.

use std::collections::{BTreeMap, HashSet, VecDeque};

use mm_log::{Frame, Level, StatsFrame};

/// Maximum entries kept (oldest dropped).
pub const MAX_ENTRIES: usize = 200_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub t: u64,
    pub source: String,
    pub level: Level,
    pub target: String,
    pub msg: String,
}

/// Row filter: minimum level, hidden sources, case-insensitive text search.
#[derive(Clone, Debug)]
pub struct Filter {
    pub min_level: Level,
    pub hidden_sources: HashSet<String>,
    pub text: String,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            min_level: Level::Trace,
            hidden_sources: HashSet::new(),
            text: String::new(),
        }
    }
}

impl Filter {
    pub fn matches(&self, e: &Entry) -> bool {
        if e.level < self.min_level || self.hidden_sources.contains(&e.source) {
            return false;
        }
        if self.text.is_empty() {
            return true;
        }
        let needle = self.text.to_lowercase();
        e.msg.to_lowercase().contains(&needle)
            || e.target.to_lowercase().contains(&needle)
            || e.source.to_lowercase().contains(&needle)
    }
}

/// `HH:MM:SS.mmm` (UTC) of a Unix-epoch millisecond timestamp.
pub fn format_time(t_ms: u64) -> String {
    let s = t_ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        (s / 3600) % 24,
        (s / 60) % 60,
        s % 60,
        t_ms % 1000
    )
}

/// One tab-separated line, as copied or saved.
pub fn format_entry(e: &Entry) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}",
        format_time(e.t),
        e.source,
        e.level.as_str(),
        e.target,
        e.msg.replace('\n', " | ")
    )
}

#[derive(Default)]
pub struct Store {
    pub entries: VecDeque<Entry>,
    next_id: u64,
    /// Known sources and whether they are currently connected.
    pub sources: BTreeMap<String, bool>,
    /// Latest stats per source.
    pub stats: BTreeMap<String, StatsFrame>,
}

impl Store {
    pub fn push_log(&mut self, source: &str, t: u64, level: Level, target: String, msg: String) {
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.next_id += 1;
        self.entries.push_back(Entry {
            id: self.next_id,
            t,
            source: source.to_string(),
            level,
            target,
            msg,
        });
    }

    /// Apply a frame from `source`.
    pub fn apply(&mut self, source: &str, frame: Frame) {
        match frame {
            Frame::Hello { .. } => {
                self.sources.insert(source.to_string(), true);
            }
            Frame::Log {
                t,
                level,
                target,
                msg,
            } => {
                self.sources.entry(source.to_string()).or_insert(true);
                self.push_log(source, t, level, target, msg);
            }
            Frame::Stats(s) => {
                self.stats.insert(source.to_string(), s);
            }
        }
    }

    pub fn disconnected(&mut self, source: &str) {
        if let Some(c) = self.sources.get_mut(source) {
            *c = false;
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn visible<'a>(&'a self, f: &'a Filter) -> impl Iterator<Item = &'a Entry> {
        self.entries.iter().filter(move |e| f.matches(e))
    }

    /// All lines passing the filter as text (for save).
    pub fn export(&self, f: &Filter) -> String {
        let mut out = String::from("time\tsource\tlevel\ttarget\tmessage\n");
        for e in self.visible(f) {
            out.push_str(&format_entry(e));
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn store() -> Store {
        let mut s = Store::default();
        s.push_log(
            "server",
            1000,
            Level::Info,
            "mm_server".into(),
            "listening on 0.0.0.0".into(),
        );
        s.push_log(
            "client:a",
            2000,
            Level::Warn,
            "mm_client".into(),
            "RTT high".into(),
        );
        s.push_log(
            "bot 1",
            3000,
            Level::Debug,
            "mm_bot".into(),
            "spawned".into(),
        );
        s.push_log(
            "client:a",
            4000,
            Level::Error,
            "mm_net".into(),
            "Connection LOST".into(),
        );
        s
    }

    fn ids(s: &Store, f: &Filter) -> Vec<u64> {
        s.visible(f).map(|e| e.id).collect()
    }

    #[test]
    fn level_filter() {
        let s = store();
        let f = Filter {
            min_level: Level::Warn,
            ..Filter::default()
        };
        assert_eq!(ids(&s, &f), [2, 4]);
    }

    #[test]
    fn source_filter() {
        let s = store();
        let mut f = Filter::default();
        f.hidden_sources.insert("client:a".into());
        assert_eq!(ids(&s, &f), [1, 3]);
    }

    #[test]
    fn text_search_is_case_insensitive_over_msg_target_source() {
        let s = store();
        let f = |t: &str| Filter {
            text: t.into(),
            ..Filter::default()
        };
        assert_eq!(ids(&s, &f("lost")), [4]);
        assert_eq!(ids(&s, &f("MM_BOT")), [3]);
        assert_eq!(ids(&s, &f("bot 1")), [3]);
        assert!(ids(&s, &f("zzz")).is_empty());
    }

    #[test]
    fn combined_filters() {
        let s = store();
        let mut f = Filter {
            min_level: Level::Info,
            text: "client".into(),
            ..Filter::default()
        };
        assert_eq!(ids(&s, &f), [2, 4]);
        f.hidden_sources.insert("client:a".into());
        assert!(ids(&s, &f).is_empty());
    }

    #[test]
    fn cap_drops_oldest_and_clear() {
        let mut s = Store::default();
        for i in 0..(MAX_ENTRIES + 5) {
            s.push_log("s", i as u64, Level::Info, "t".into(), "m".into());
        }
        assert_eq!(s.entries.len(), MAX_ENTRIES);
        assert_eq!(s.entries.front().map(|e| e.id), Some(6));
        s.clear();
        assert!(s.entries.is_empty());
    }

    #[test]
    fn apply_tracks_sources_and_stats() {
        let mut s = Store::default();
        s.apply(
            "c",
            Frame::Hello {
                v: 1,
                source: "c".into(),
            },
        );
        s.apply(
            "c",
            Frame::Stats(StatsFrame {
                rtt_ms: 7.0,
                ..Default::default()
            }),
        );
        assert_eq!(s.sources.get("c"), Some(&true));
        assert_eq!(s.stats.get("c").map(|x| x.rtt_ms), Some(7.0));
        s.disconnected("c");
        assert_eq!(s.sources.get("c"), Some(&false));
    }

    #[test]
    fn format_and_export() {
        let s = store();
        assert_eq!(format_time(3_723_456), "01:02:03.456");
        let f = Filter {
            min_level: Level::Error,
            ..Filter::default()
        };
        let text = s.export(&f);
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("00:00:04.000\tclient:a\tERROR\tmm_net\tConnection LOST"));
    }
}
