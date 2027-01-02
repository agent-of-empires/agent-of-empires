//! Progress events for startup data migrations.
//!
//! A migration can run for minutes (copying agent stores, probing a container
//! runtime). With nothing but a spinner the user cannot tell work from a hang.
//! The runner installs a reporter for the duration of a run and migrations
//! call `step`, `progress` and `notice` from wherever the work happens; with
//! no reporter installed every call is a no-op.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A migration begins. `position` and `total` count this run's pending set.
    Started {
        version: u32,
        name: &'static str,
        position: usize,
        total: usize,
    },
    /// A discrete phase of the current migration, replacing the previous one.
    Step(String),
    /// A frequent refinement of the current step (bytes copied so far). Line
    /// renderers without in-place updates drop these.
    Progress(String),
    /// A line worth keeping on screen: a deferral, something skipped, a hint.
    Notice(String),
    SandboxDeferred {
        id: String,
        message: String,
    },
    Finished {
        version: u32,
        elapsed: Duration,
    },
}

pub type Reporter = Arc<dyn Fn(Event) + Send + Sync>;

/// A reporter for callers with no screen of their own: the store move on the
/// container path runs while a user waits, so it must leave a trail even when
/// nothing installed a renderer. `Progress` is dropped, being the per-100-file
/// refinement, and everything else is logged once.
pub fn tracing_reporter() -> Reporter {
    Arc::new(|event| match event {
        Event::Started { version, name, .. } => {
            tracing::info!(target: "migrations", version, name, "running migration");
        }
        Event::Step(message) => tracing::info!(target: "migrations", "{message}"),
        Event::Notice(message) | Event::SandboxDeferred { message, .. } => {
            tracing::warn!(target: "migrations", "{message}");
        }
        Event::Finished { version, elapsed } => {
            tracing::info!(
                target: "migrations",
                version,
                duration_ms = elapsed.as_millis() as u64,
                "migration completed"
            );
        }
        Event::Progress(_) => {}
    })
}

thread_local! {
    /// Reporters installed on this thread, oldest first. Thread-local because
    /// a migration reports from the thread that runs it, and two can run at
    /// once (the boot pass and a store move from a session launch); a
    /// process-wide slot would route one's events to the other's renderer.
    /// The set holds the sandboxes [`sandbox_kept`] reported to that reporter.
    static REPORTERS: RefCell<Vec<(u64, Reporter, BTreeSet<String>)>> =
        const { RefCell::new(Vec::new()) };
    static ANNOUNCED: Cell<bool> = const { Cell::new(false) };
}

static NEXT_REPORTER_ID: AtomicU64 = AtomicU64::new(1);

/// Installs `reporter` on this thread until the returned guard drops. Events
/// go to the newest installed reporter whose guard is still alive, so guards
/// may drop in any order: each removes only its own registration. `None`
/// installs nothing and leaves an outer reporter, if any, in effect.
pub(crate) fn install(reporter: Option<Reporter>) -> ReporterGuard {
    let id = reporter.map(|reporter| {
        let id = NEXT_REPORTER_ID.fetch_add(1, Ordering::Relaxed);
        REPORTERS.with(|reporters| reporters.borrow_mut().push((id, reporter, BTreeSet::new())));
        id
    });
    ReporterGuard(id)
}

pub(crate) struct ReporterGuard(Option<u64>);

impl Drop for ReporterGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            REPORTERS.with(|reporters| reporters.borrow_mut().retain(|(other, ..)| *other != id));
        }
    }
}

pub(super) fn install_announced(announced: bool) -> AnnouncedGuard {
    AnnouncedGuard(ANNOUNCED.replace(announced))
}

pub(super) fn announced() -> bool {
    ANNOUNCED.get()
}

pub(super) struct AnnouncedGuard(bool);

impl Drop for AnnouncedGuard {
    fn drop(&mut self) {
        ANNOUNCED.set(self.0);
    }
}

pub(crate) fn report(event: Event) {
    let reporter = REPORTERS.with(|reporters| {
        reporters
            .borrow()
            .last()
            .map(|(_, reporter, _)| reporter.clone())
    });
    if let Some(reporter) = reporter {
        reporter(event);
    }
}

pub(crate) fn step(message: impl Into<String>) {
    report(Event::Step(message.into()));
}

pub(crate) fn progress(message: impl Into<String>) {
    report(Event::Progress(message.into()));
}

pub(crate) fn notice(message: impl Into<String>) {
    report(Event::Notice(message.into()));
}

/// Reports a sandbox as pending, unless [`sandbox_kept`] already told this run why it is.
pub(super) fn sandbox_deferred(id: &str, message: impl std::fmt::Display) {
    let told = REPORTERS.with(|reporters| {
        let reporters = reporters.borrow();
        reporters.last().is_some_and(|(.., kept)| kept.contains(id))
    });
    if told {
        return;
    }
    report(Event::SandboxDeferred {
        id: id.to_owned(),
        message: format!("sandbox {id}: {message}"),
    });
}

/// [`sandbox_deferred`] for a container only the user may remove. Later passes of the run meet
/// the same container and must not report another cause.
pub(super) fn sandbox_kept(id: &str, refusal: &crate::session::SandboxRefusal) {
    sandbox_deferred(id, refusal);
    REPORTERS.with(|reporters| {
        if let Some((.., kept)) = reporters.borrow_mut().last_mut() {
            kept.insert(id.to_owned());
        }
    });
}

/// Renders events into one status line plus a queue of lines to keep, for a
/// terminal that redraws the status line in place (the TUI boot spinner, a CLI
/// on a TTY).
#[derive(Default)]
pub struct ConsoleProgress {
    label: String,
    step: String,
    detail: String,
    started: Option<Instant>,
    lines: Vec<String>,
}

impl ConsoleProgress {
    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Started {
                version,
                name,
                position,
                total,
            } => {
                self.label = if total > 1 {
                    format!("Data migration {position}/{total} (v{version} {name})")
                } else {
                    format!("Data migration v{version} ({name})")
                };
                self.step.clear();
                self.detail.clear();
                self.started = Some(Instant::now());
            }
            Event::Step(step) => {
                self.step = step;
                self.detail.clear();
            }
            Event::Progress(detail) => self.detail = detail,
            Event::Notice(line) | Event::SandboxDeferred { message: line, .. } => {
                self.lines.push(line);
            }
            Event::Finished { elapsed, .. } => {
                // Sub-second migrations are not worth a line.
                if elapsed >= Duration::from_secs(1) {
                    self.lines.push(format!(
                        "{} done in {}",
                        self.label,
                        format_elapsed(elapsed)
                    ));
                }
                self.started = None;
            }
        }
    }

    /// The current activity under the migration's label, or `None` when no
    /// migration is running.
    pub fn status_line(&self) -> Option<String> {
        let activity = self.activity()?;
        Some(if self.step.is_empty() {
            format!("{} {activity}", self.label)
        } else {
            format!("{}: {activity}", self.label)
        })
    }

    /// The current step, its latest progress and the elapsed time, for a
    /// renderer with a label of its own.
    pub fn activity(&self) -> Option<String> {
        let started = self.started?;
        let mut line = self.step.clone();
        if !self.detail.is_empty() {
            line.push_str(", ");
            line.push_str(&self.detail);
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&format!("({})", format_elapsed(started.elapsed())));
        Some(line)
    }

    /// Lines queued since the last call, oldest first.
    pub fn take_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lines)
    }
}

pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs >= 10 {
        format!("{secs}s")
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    if bytes >= 10 * MB {
        format!("{} MB", bytes / MB)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Clamp `line` to `width` terminal columns by eliding its middle, so a
/// status line redrawn in place with `\r` + erase-line never wraps onto rows
/// the erase cannot reach. Paths make these lines long; keeping both ends
/// keeps the counts and the elapsed time readable. Measured in display cells
/// over grapheme clusters, so a wide glyph counts as two columns and a
/// combining mark as none, and no cluster is ever split.
pub fn fit_width(line: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    if width == 0 || line.width() <= width {
        return line.to_string();
    }
    let clusters: Vec<(&str, usize)> = line
        .graphemes(true)
        .map(|cluster| (cluster, cluster.width()))
        .collect();
    // Clusters from the front whose widths fit in `budget`.
    let take_head = |budget: usize| {
        let mut used = 0;
        clusters
            .iter()
            .take_while(|(_, cells)| {
                used += cells;
                used <= budget
            })
            .count()
    };
    if width < 8 {
        return clusters[..take_head(width)]
            .iter()
            .map(|(cluster, _)| *cluster)
            .collect();
    }
    let keep = width - 1;
    let head = take_head(keep / 2);
    let mut used = 0;
    let tail = clusters
        .iter()
        .rev()
        .take_while(|(_, cells)| {
            used += cells;
            used <= keep - keep / 2
        })
        .count();
    let mut out: String = clusters[..head]
        .iter()
        .map(|(cluster, _)| *cluster)
        .collect();
    out.push('\u{2026}');
    out.extend(
        clusters[clusters.len() - tail..]
            .iter()
            .map(|(cluster, _)| *cluster),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn recording(seen: &Arc<Mutex<Vec<Event>>>) -> Reporter {
        let sink = seen.clone();
        Arc::new(move |event| sink.lock().unwrap().push(event))
    }

    /// Guards may overlap and drop in either order: the newest live reporter
    /// gets the events, a dropped guard takes only its own registration with
    /// it, and nothing is resurrected once every guard is gone.
    #[test]
    fn overlapping_guards_route_to_the_newest_live_reporter() {
        let a = Arc::new(Mutex::new(Vec::new()));
        let b = Arc::new(Mutex::new(Vec::new()));
        let drained = |seen: &Arc<Mutex<Vec<Event>>>| std::mem::take(&mut *seen.lock().unwrap());

        // Non-LIFO: the older guard drops first.
        let guard_a = install(Some(recording(&a)));
        let guard_b = install(Some(recording(&b)));
        step("both");
        drop(guard_a);
        step("b only");
        drop(guard_b);
        step("nobody");
        assert!(
            drained(&a).is_empty(),
            "a was never the newest live reporter"
        );
        assert_eq!(
            drained(&b),
            vec![Event::Step("both".into()), Event::Step("b only".into())]
        );

        // Nested LIFO: the inner guard hands back to the outer one.
        let guard_a = install(Some(recording(&a)));
        {
            let _guard_b = install(Some(recording(&b)));
            step("inner");
        }
        step("outer again");
        drop(guard_a);
        step("nobody");
        assert_eq!(drained(&a), vec![Event::Step("outer again".into())]);
        assert_eq!(drained(&b), vec![Event::Step("inner".into())]);

        // `None` installs nothing, so an outer reporter keeps receiving.
        let _guard_a = install(Some(recording(&a)));
        {
            let _silent = install(None);
            step("through none");
        }
        assert_eq!(drained(&a), vec![Event::Step("through none".into())]);
    }
}
