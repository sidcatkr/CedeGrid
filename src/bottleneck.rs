//! Single-core bottleneck detection (003 FR-060 to FR-062, SC-008, research R13). Pure and
//! deterministic: it reads nothing and changes nothing, and only names likely causes.
//!
//! A run is flagged when, for each of the last `bottleneck.window_intervals` intervals, its
//! busiest thread holds at least [`BUSIEST_THREAD_MIN_MILLICORES`] while the rest of the run
//! uses less than half of its other granted cores. One granted core never flags, and an unknown
//! reading breaks the window. The flag ends at the first interval that fails the rule.
//!
//! Intervals are numbered by [`Detector::observe`] calls, from 0. A flag serializes as a run
//! flag, with causes in this order (thread variables in [`THREAD_VARIABLES`] order):
//!
//! ```json
//! {"kind":"bottleneck","since_interval":3,"causes":[
//!   {"cause":"thread_variable","name":"OMP_NUM_THREADS"},
//!   {"cause":"main_thread"}]}
//! ```
//!
//! `cause` is `thread_variable` (with `name`), `main_thread` or `one_thread`; there is always at
//! least one. Environment values are never kept: only which listed names were set to 1 (FR-009).

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::ops::RangeInclusive;

/// Thread-count variables read once from the launch environment.
pub const THREAD_VARIABLES: [&str; 5] = [
    "OMP_NUM_THREADS",
    "MKL_NUM_THREADS",
    "OPENBLAS_NUM_THREADS",
    "NUMEXPR_NUM_THREADS",
    "VECLIB_MAXIMUM_THREADS",
];

/// The thread variables `--threads auto` sets to the granted core count (FR-061), listed once
/// where the launch sets them.
pub use crate::execution_model::THREAD_COUNT_VARIABLES as THREADS_AUTO_VARIABLES;

/// R13: the busiest thread holds at least 90% of one core.
pub const BUSIEST_THREAD_MIN_MILLICORES: u64 = 900;

/// R13: the rest of the run stays below half of each other granted core.
pub const REST_BELOW_MILLICORES_PER_OTHER_CORE: u64 = 1000 / 2;

/// The valid `bottleneck.window_intervals`; [`Detector::new`] clamps into it.
pub const WINDOW_INTERVALS: RangeInclusive<u32> = 2..=1000;

/// One interval's per-thread usage of a run, with the cores it was granted then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub busiest_thread_millicores: u64,
    /// The busiest thread's ID equals the run's root process ID.
    pub busiest_is_main: bool,
    pub run_millicores: u64,
    pub granted_cores: u32,
}

impl Reading {
    /// Whether this interval meets the R13 rule. A run total below its busiest thread is an
    /// inconsistent reading, which is no evidence either.
    pub fn qualifies(&self) -> bool {
        let Some(rest) = self
            .run_millicores
            .checked_sub(self.busiest_thread_millicores)
        else {
            return false;
        };
        self.granted_cores >= 2
            && self.busiest_thread_millicores >= BUSIEST_THREAD_MIN_MILLICORES
            && rest
                < REST_BELOW_MILLICORES_PER_OTHER_CORE
                    .saturating_mul(u64::from(self.granted_cores - 1))
    }
}

/// A likely cause of a bottleneck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case", deny_unknown_fields)]
pub enum Cause {
    /// A listed thread variable was set to 1 at launch.
    ThreadVariable { name: String },
    /// The busiest thread was the main thread on most intervals of the window.
    MainThread,
    /// Neither applies: the program does its work on one thread.
    OneThread,
}

/// A flagged single-core bottleneck.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "Flag", from = "Flag")]
pub struct Bottleneck {
    /// The first interval of the qualifying run of intervals; the flag shows from interval
    /// `since_interval + window_intervals - 1`.
    pub since_interval: u64,
    /// At least one.
    pub causes: Vec<Cause>,
}

/// The run-flag shape: serde's tag on a struct is not checked when read, an enum's is.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Flag {
    Bottleneck {
        since_interval: u64,
        causes: Vec<Cause>,
    },
}

impl From<Bottleneck> for Flag {
    fn from(flag: Bottleneck) -> Self {
        Flag::Bottleneck {
            since_interval: flag.since_interval,
            causes: flag.causes,
        }
    }
}

impl From<Flag> for Bottleneck {
    fn from(flag: Flag) -> Self {
        let Flag::Bottleneck {
            since_interval,
            causes,
        } = flag;
        Bottleneck {
            since_interval,
            causes,
        }
    }
}

/// Per-run detection state.
#[derive(Debug, Clone)]
pub struct Detector {
    window: usize,
    /// Listed variables set to 1 at launch, in [`THREAD_VARIABLES`] order.
    at_one: Vec<&'static str>,
    /// The next interval's number.
    next: u64,
    /// The first interval of the current run of qualifying intervals.
    since: Option<u64>,
    /// Whether the busiest thread was the main thread, for the last qualifying intervals, at
    /// most a window of them.
    main: VecDeque<bool>,
}

impl Detector {
    /// A run's detector, from its `window_intervals` and its launch environment, read once.
    /// A variable counts as 1 when its value, or for a list its first (outermost) entry, is 1.
    pub fn new<K, V>(window_intervals: u32, launch_env: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let mut at_one = [false; THREAD_VARIABLES.len()];
        for (name, value) in launch_env {
            if let Some(index) = THREAD_VARIABLES
                .iter()
                .position(|listed| name.as_ref() == OsStr::new(listed))
            {
                at_one[index] = value.as_ref().to_str().is_some_and(is_one);
            }
        }
        let window = window_intervals.clamp(*WINDOW_INTERVALS.start(), *WINDOW_INTERVALS.end());
        Self {
            window: window as usize,
            at_one: THREAD_VARIABLES
                .iter()
                .zip(at_one)
                .filter_map(|(name, one)| one.then_some(*name))
                .collect(),
            next: 0,
            since: None,
            main: VecDeque::new(),
        }
    }

    /// One interval's reading, None when unknown; returns the flag while the rule has held for
    /// the whole window.
    pub fn observe(&mut self, reading: Option<Reading>) -> Option<Bottleneck> {
        let interval = self.next;
        self.next = self.next.saturating_add(1);
        let Some(reading) = reading.filter(Reading::qualifies) else {
            self.since = None;
            self.main.clear();
            return None;
        };
        let since = *self.since.get_or_insert(interval);
        self.main.push_back(reading.busiest_is_main);
        if self.main.len() > self.window {
            self.main.pop_front();
        }
        (self.main.len() == self.window).then(|| Bottleneck {
            since_interval: since,
            causes: self.causes(),
        })
    }

    fn causes(&self) -> Vec<Cause> {
        let mut causes: Vec<Cause> = self
            .at_one
            .iter()
            .map(|name| Cause::ThreadVariable {
                name: (*name).to_string(),
            })
            .collect();
        let main = self.main.iter().filter(|main| **main).count();
        if main * 2 > self.main.len() {
            causes.push(Cause::MainThread);
        }
        if causes.is_empty() {
            causes.push(Cause::OneThread);
        }
        causes
    }
}

fn is_one(value: &str) -> bool {
    value
        .split(',')
        .next()
        .is_some_and(|first| first.trim().parse::<u64>() == Ok(1))
}

/// The bottleneck's message: what holds, its likely causes, and what to change (FR-062).
pub fn message(bottleneck: &Bottleneck) -> String {
    let mut variables = Vec::new();
    let mut main = false;
    let mut one = false;
    for cause in &bottleneck.causes {
        match cause {
            Cause::ThreadVariable { name } => variables.push(name.as_str()),
            Cause::MainThread => main = true,
            Cause::OneThread => one = true,
        }
    }
    let mut reasons = Vec::new();
    if !variables.is_empty() {
        let verb = if variables.len() == 1 { "is" } else { "are" };
        reasons.push(format!("{} {verb} 1", join(&variables, "and")));
    }
    if main {
        reasons.push("the main thread does most of the work".to_string());
    }
    if one || reasons.is_empty() {
        reasons.push("the program does its work on one thread".to_string());
    }
    let (auto, manual): (Vec<&str>, Vec<&str>) = variables
        .iter()
        .partition(|name| THREADS_AUTO_VARIABLES.contains(name));
    let mut fixes = Vec::new();
    if !auto.is_empty() {
        fixes.push(format!(
            "run with --threads auto to set {} to the granted core count",
            join(&auto, "and")
        ));
    }
    if !manual.is_empty() {
        let count = if auto.is_empty() {
            "the granted core count"
        } else {
            "the same count"
        };
        fixes.push(format!("set {} to {count}", join(&manual, "and")));
    }
    if main {
        fixes.push("move data loading and other work off the main thread".to_string());
    }
    fixes.push("submit many independent pieces of work as separate tasks".to_string());
    let reasons: Vec<&str> = reasons.iter().map(String::as_str).collect();
    let fixes: Vec<&str> = fixes.iter().map(String::as_str).collect();
    format!(
        "One thread keeps a core busy while the run uses less than half of its other granted \
         cores, likely because {}. To use the other cores, {}.",
        join(&reasons, "and"),
        join(&fixes, "or")
    )
}

/// `a`, `a and b`, `a, b and c`.
fn join(items: &[&str], last: &str) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., final_item] => format!("{} {last} {final_item}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: u32 = 10;

    /// One thread at a full core, the other three granted cores idle.
    fn single(main: bool) -> Option<Reading> {
        Some(Reading {
            busiest_thread_millicores: 990,
            busiest_is_main: main,
            run_millicores: 1100,
            granted_cores: 4,
        })
    }

    fn detector(env: &[(&str, &str)]) -> Detector {
        Detector::new(WINDOW, env.iter().copied())
    }

    /// The flag shows on the window's last qualifying interval, not before, so it is shown
    /// within three monitor intervals after the window (SC-008).
    #[test]
    fn flags_exactly_after_the_window() {
        let mut detector = detector(&[]);
        for interval in 0..WINDOW - 1 {
            assert_eq!(detector.observe(single(false)), None, "interval {interval}");
        }
        let flag = detector.observe(single(false)).unwrap();
        assert_eq!(flag.since_interval, 0);
        assert!(!flag.causes.is_empty());
        // It keeps holding, with the same start.
        assert_eq!(detector.observe(single(false)).unwrap().since_interval, 0);
    }

    #[test]
    fn the_rule_follows_r13() {
        let reading = |busiest, run, cores| Reading {
            busiest_thread_millicores: busiest,
            busiest_is_main: false,
            run_millicores: run,
            granted_cores: cores,
        };
        assert!(reading(900, 900, 2).qualifies());
        assert!(!reading(899, 899, 2).qualifies());
        // The rest must stay below half of the other cores: 3 other cores, below 1500.
        assert!(reading(1000, 2499, 4).qualifies());
        assert!(!reading(1000, 2500, 4).qualifies());
        // One granted core, or none, never qualifies.
        assert!(!reading(1000, 1000, 1).qualifies());
        assert!(!reading(1000, 1000, 0).qualifies());
        // A run total below its busiest thread is inconsistent.
        assert!(!reading(1000, 999, 4).qualifies());
    }

    #[test]
    fn one_granted_core_never_flags() {
        let mut detector = detector(&[("OMP_NUM_THREADS", "1")]);
        let reading = Reading {
            granted_cores: 1,
            ..single(true).unwrap()
        };
        for _ in 0..3 * WINDOW {
            assert_eq!(detector.observe(Some(reading)), None);
        }
    }

    #[test]
    fn an_unknown_reading_breaks_the_window() {
        let mut detector = detector(&[]);
        for _ in 0..WINDOW - 1 {
            detector.observe(single(false));
        }
        assert_eq!(detector.observe(None), None);
        for _ in 0..WINDOW - 1 {
            assert_eq!(detector.observe(single(false)), None);
        }
        // Interval 10 was unknown; the window starts again at 11.
        assert_eq!(detector.observe(single(false)).unwrap().since_interval, 10);
    }

    /// A run that uses its other cores is not a bottleneck, however busy one thread is.
    #[test]
    fn a_busy_rest_of_the_run_never_flags() {
        let mut detector = detector(&[("OMP_NUM_THREADS", "1")]);
        let busy = Reading {
            busiest_thread_millicores: 1000,
            busiest_is_main: true,
            run_millicores: 3200,
            granted_cores: 4,
        };
        for _ in 0..3 * WINDOW {
            assert_eq!(detector.observe(Some(busy)), None);
        }
    }

    #[test]
    fn the_flag_ends_at_the_first_failing_interval() {
        let mut detector = detector(&[]);
        for _ in 0..WINDOW {
            detector.observe(single(false));
        }
        let busy = Reading {
            run_millicores: 4000,
            ..single(false).unwrap()
        };
        assert_eq!(detector.observe(Some(busy)), None);
        // No lingering: the next qualifying interval starts a new window.
        assert_eq!(detector.observe(single(false)), None);
    }

    #[test]
    fn each_cause_is_named_and_one_always_is() {
        let flag = |env: &[(&str, &str)], main: bool| {
            let mut detector = detector(env);
            (0..WINDOW)
                .filter_map(|_| detector.observe(single(main)))
                .last()
                .unwrap()
                .causes
        };
        let variable = |name: &str| Cause::ThreadVariable { name: name.into() };
        assert_eq!(flag(&[], false), vec![Cause::OneThread]);
        assert_eq!(flag(&[], true), vec![Cause::MainThread]);
        assert_eq!(
            flag(
                &[
                    ("NUMEXPR_NUM_THREADS", "1"),
                    ("OMP_NUM_THREADS", " 1 "),
                    ("MKL_NUM_THREADS", "4"),
                    ("PATH", "1"),
                ],
                true
            ),
            vec![
                variable("OMP_NUM_THREADS"),
                variable("NUMEXPR_NUM_THREADS"),
                Cause::MainThread
            ]
        );
        // A list's outermost level counts; other values do not.
        assert_eq!(
            flag(&[("OMP_NUM_THREADS", "1,8")], false),
            vec![variable("OMP_NUM_THREADS")]
        );
        for value in ["", "0", "2", "auto", "1.0", "8,1"] {
            assert_eq!(
                flag(&[("OMP_NUM_THREADS", value)], false),
                vec![Cause::OneThread],
                "{value:?}"
            );
        }
    }

    /// The main thread is a cause only when it was the busiest on most intervals of the window.
    #[test]
    fn the_main_thread_needs_most_of_the_window() {
        let mut detector = detector(&[]);
        let mut last = None;
        for interval in 0..WINDOW {
            last = detector.observe(single(interval >= WINDOW / 2));
        }
        assert_eq!(last.unwrap().causes, vec![Cause::OneThread]);
        last = detector.observe(single(true));
        assert_eq!(last.unwrap().causes, vec![Cause::MainThread]);
    }

    #[test]
    fn the_window_is_clamped_into_its_range() {
        for (asked, flags_on) in [(0, 2), (1, 2), (5000, 1000)] {
            let mut detector = Detector::new(asked, std::iter::empty::<(&str, &str)>());
            let first = (1..=flags_on + 1)
                .find(|_| detector.observe(single(false)).is_some())
                .unwrap();
            assert_eq!(first, flags_on, "window {asked}");
        }
    }

    #[test]
    fn the_message_names_causes_and_the_separate_tasks_hint() {
        let message_for = |causes: Vec<Cause>| {
            message(&Bottleneck {
                since_interval: 0,
                causes,
            })
        };
        let variable = |name: &str| Cause::ThreadVariable { name: name.into() };
        let text = message_for(vec![variable("OMP_NUM_THREADS"), Cause::MainThread]);
        assert_eq!(
            text,
            "One thread keeps a core busy while the run uses less than half of its other granted \
             cores, likely because OMP_NUM_THREADS is 1 and the main thread does most of the \
             work. To use the other cores, run with --threads auto to set OMP_NUM_THREADS to the \
             granted core count, move data loading and other work off the main thread or submit \
             many independent pieces of work as separate tasks."
        );
        let text = message_for(vec![Cause::OneThread]);
        assert_eq!(
            text,
            "One thread keeps a core busy while the run uses less than half of its other granted \
             cores, likely because the program does its work on one thread. To use the other \
             cores, submit many independent pieces of work as separate tasks."
        );
        // `--threads auto` is offered only for the variables it sets.
        let text = message_for(vec![variable("VECLIB_MAXIMUM_THREADS")]);
        assert!(text.contains("VECLIB_MAXIMUM_THREADS is 1"), "{text}");
        assert!(!text.contains("--threads auto"), "{text}");
        assert!(
            text.contains("set VECLIB_MAXIMUM_THREADS to the granted core count"),
            "{text}"
        );
        let text = message_for(vec![
            variable("OMP_NUM_THREADS"),
            variable("MKL_NUM_THREADS"),
            variable("NUMEXPR_NUM_THREADS"),
        ]);
        assert!(
            text.contains("OMP_NUM_THREADS, MKL_NUM_THREADS and NUMEXPR_NUM_THREADS are 1"),
            "{text}"
        );
        assert!(
            text.contains(
                "--threads auto to set OMP_NUM_THREADS and MKL_NUM_THREADS to the granted core \
                 count, set NUMEXPR_NUM_THREADS to the same count or submit"
            ),
            "{text}"
        );
        // An empty cause list still names one.
        assert!(message_for(vec![]).contains("on one thread"));
        for causes in [
            vec![Cause::OneThread],
            vec![Cause::MainThread],
            vec![variable("OMP_NUM_THREADS"), Cause::MainThread],
        ] {
            let text = message_for(causes);
            assert!(text.contains("separate tasks"), "{text}");
            assert!(text.matches(". ").count() <= 1, "{text}");
            for decoration in ['\u{b7}', '\u{2022}', '\u{2014}', '|'] {
                assert!(!text.contains(decoration), "{text}");
            }
        }
    }

    #[test]
    fn the_flag_serializes_as_a_run_flag() {
        let flag = Bottleneck {
            since_interval: 3,
            causes: vec![
                Cause::ThreadVariable {
                    name: "OMP_NUM_THREADS".into(),
                },
                Cause::MainThread,
                Cause::OneThread,
            ],
        };
        let json = serde_json::to_string(&flag).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"bottleneck","since_interval":3,"causes":[{"cause":"thread_variable","name":"OMP_NUM_THREADS"},{"cause":"main_thread"},{"cause":"one_thread"}]}"#
        );
        assert_eq!(serde_json::from_str::<Bottleneck>(&json).unwrap(), flag);
        for bad in [
            r#"{"kind":"starved","since_interval":3,"causes":[]}"#,
            r#"{"kind":"bottleneck","since_interval":3,"causes":[{"cause":"other"}]}"#,
            r#"{"kind":"bottleneck","since_interval":3,"causes":[],"extra":1}"#,
        ] {
            assert!(serde_json::from_str::<Bottleneck>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_threads_auto_variables_are_the_first_three() {
        assert_eq!(
            THREADS_AUTO_VARIABLES,
            ["OMP_NUM_THREADS", "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS"]
        ); // The detector reads the same three first.
        assert_eq!(THREAD_VARIABLES[..3], THREADS_AUTO_VARIABLES);
    }
}
