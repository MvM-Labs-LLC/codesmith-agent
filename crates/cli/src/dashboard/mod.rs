//! `codesmith dashboard` — the live table of running sessions.
//!
//! Reads the heartbeat records in [`registry`] (see there for who writes
//! them and what they do not cover) every [`REFRESH`] and redraws the table
//! in place: session id, directory, task, turn elapsed, context occupancy,
//! model, with each running sub-agent nested under its session.
//!
//! The redraw is the REPL live region's protocol — erase the rows the last
//! frame wrote, then write the new frame from the same top row
//! ([`clear_sequence`], [`wrapped_rows`]) — so no frame is left behind in
//! scrollback.
//!
//! Known limitations:
//! - Ctrl+C is the only quit key; there is no `q`.
//! - The columns take their natural width: a terminal narrower than the
//!   table wraps the rows.
//! - Redirected stdout prints one plain snapshot and exits. A pipe has no
//!   screen to redraw in, and redirected output must not carry escape
//!   sequences.
//! - English only, like the other headless commands.

pub(crate) mod registry;

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use codesmith_agent_runtime::utils::display_path;
use codesmith_session::store::truncate_id;
use colored::Colorize;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::interactive::render::{clear_sequence, terminal_columns, wrapped_rows};
use crate::interactive::status::{
    ContextLevel, context_level, format_elapsed_compact, format_token_count_compact,
};
use registry::{LiveChild, LiveRecord};

/// How often the table is redrawn.
const REFRESH: Duration = Duration::from_secs(5);
/// The directory column: over this many characters the front becomes `..`.
/// Counted in characters, padded by display width.
const DIRECTORY_CHARS: usize = 16;
const TASK_CHARS: usize = 16;
const MODEL_WIDTH: usize = 28;
/// A cell with no value. ASCII on purpose: `–` and `…` are East-Asian
/// Ambiguous and take two cells on a CJK terminal, which would break the
/// column alignment.
const NONE: &str = "-";
const PAD: &str = "  ";
const HEADERS: [&str; 6] = ["SESSION", "DIRECTORY", "TASK", "ELAPSED", "CTX", "MODEL"];

/// Run `codesmith dashboard` until Ctrl+C.
pub(crate) async fn run() -> anyhow::Result<()> {
    let sessions_dir = codesmith_session::store::default_sessions_dir()?;
    if !std::io::stdout().is_terminal() {
        println!("{}", frame(&sessions_dir).await);
        return Ok(());
    }
    let mut ticker = tokio::time::interval(REFRESH);
    let mut drawn_rows = 0usize;
    // Ctrl+C is this loop's while it runs: the process-wide cleanup task
    // would otherwise exit first and leave the table on screen.
    let _sigint = crate::interactive::SigintHandoff::arm();
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = tokio::signal::ctrl_c() => {
                erase(drawn_rows);
                let _ = std::io::stdout().flush();
                std::process::exit(130);
            }
        }
        let frame = frame(&sessions_dir).await;
        erase(drawn_rows);
        print!("{frame}");
        let _ = std::io::stdout().flush();
        drawn_rows = wrapped_rows(&frame, terminal_columns());
    }
}

async fn frame(sessions_dir: &Path) -> String {
    let now = Utc::now();
    render_frame(&registry::list_live(sessions_dir, now).await, now)
}

/// Erase the rows the last frame wrote. The caret ends on the region's top
/// row, where the next frame starts.
fn erase(rows: usize) {
    if rows > 0 {
        print!("{}", clear_sequence(rows, None));
    }
}

/// The whole table: a title line, the header, then each session with its
/// running children nested under it.
fn render_frame(records: &[LiveRecord], now: DateTime<Utc>) -> String {
    let mut table: Vec<[Cell; 6]> = vec![std::array::from_fn(|column| {
        Cell::new(HEADERS[column], Tint::Dim)
    })];
    for record in records {
        table.push(session_row(record, now));
        for child in &record.children {
            table.push(child_row(record, child, now));
        }
    }
    let widths = std::array::from_fn::<usize, 6, _>(|column| {
        table
            .iter()
            .map(|row| row[column].text.width())
            .max()
            .unwrap_or(0)
    });
    let mut lines = vec![title_line(records.len())];
    for row in &table {
        lines.push(
            row.iter()
                .zip(widths)
                .map(|(cell, width)| paint(cell, width))
                .collect::<Vec<_>>()
                .join(PAD),
        );
    }
    lines.join("\n")
}

fn title_line(sessions: usize) -> String {
    let count = if sessions == 0 {
        "No running sessions".to_string()
    } else {
        format!("Running sessions: {sessions}")
    };
    format!("{count} · refresh {}s · Ctrl+C to quit", REFRESH.as_secs())
        .dimmed()
        .to_string()
}

fn session_row(record: &LiveRecord, now: DateTime<Utc>) -> [Cell; 6] {
    let (context, context_tint) = context_cell(record.context);
    [
        id_cell(
            0,
            record.turn_started_at.is_some(),
            record.session_id.as_deref(),
        ),
        Cell::plain(drop_head(&display_path(&record.workspace), DIRECTORY_CHARS)),
        Cell::plain(
            record
                .title
                .as_deref()
                .map_or_else(|| NONE.to_string(), |title| take_chars(title, TASK_CHARS)),
        ),
        elapsed_cell(record.turn_started_at, now),
        Cell {
            text: context,
            tint: context_tint,
        },
        Cell::plain(crate::localization::truncate_to_width(
            &record.model,
            MODEL_WIDTH,
        )),
    ]
}

fn child_row(parent: &LiveRecord, child: &LiveChild, now: DateTime<Utc>) -> [Cell; 6] {
    [
        id_cell(1, true, Some(&child.agent_id)),
        Cell::plain(drop_head(&display_path(&parent.workspace), DIRECTORY_CHARS)),
        Cell::plain(take_chars(&child.objective, TASK_CHARS)),
        elapsed_cell(Some(child.started_at), now),
        Cell::plain(NONE.to_string()),
        Cell::plain(child.model.as_deref().map_or_else(
            || NONE.to_string(),
            |model| crate::localization::truncate_to_width(model, MODEL_WIDTH),
        )),
    ]
}

/// `-- ◉ a1b2c3d4`: the tree prefix, the state dot (`◉` working, `●` idle,
/// the REPL status line's glyphs) and the short session id.
fn id_cell(depth: usize, working: bool, session_id: Option<&str>) -> Cell {
    let (dot, tint) = if working {
        ("◉", Tint::Cyan)
    } else {
        ("●", Tint::Dim)
    };
    Cell {
        text: format!(
            "{}{dot} {}",
            tree_prefix(depth),
            session_id.map_or(NONE, truncate_id)
        ),
        tint,
    }
}

/// `-- ` for a session, ` \-- ` for its child: one more indent per level.
fn tree_prefix(depth: usize) -> String {
    if depth == 0 {
        "-- ".to_string()
    } else {
        format!("{}\\-- ", " ".repeat(2 * depth - 1))
    }
}

fn elapsed_cell(started: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Cell {
    Cell {
        text: started.map_or_else(
            || NONE.to_string(),
            |started| format_elapsed_compact(seconds_since(started, now)),
        ),
        tint: if started.is_some() {
            Tint::Plain
        } else {
            Tint::Dim
        },
    }
}

fn seconds_since(started: DateTime<Utc>, now: DateTime<Utc>) -> u64 {
    now.signed_duration_since(started).num_seconds().max(0) as u64
}

/// `45% (90k/200k)`, tinted by the status line's warning levels.
fn context_cell(context: Option<(i64, u32)>) -> (String, Tint) {
    let Some((used, max)) = context else {
        return (NONE.to_string(), Tint::Dim);
    };
    let percent = if max == 0 {
        0.0
    } else {
        (used.max(0) as f64 / f64::from(max) * 100.0).clamp(0.0, 100.0)
    };
    let tint = match context_level(percent) {
        ContextLevel::Normal => Tint::Plain,
        ContextLevel::Warn => Tint::Warn,
        ContextLevel::Alert => Tint::Alert,
    };
    (
        format!(
            "{percent:.0}% ({}/{})",
            format_token_count_compact(used),
            format_token_count_compact(i64::from(max))
        ),
        tint,
    )
}

/// A cell padded to its column's display width, tinted after the padding so
/// the escape sequences sit outside the measured text.
fn paint(cell: &Cell, width: usize) -> String {
    let mut text = cell.text.clone();
    text.extend(std::iter::repeat_n(
        ' ',
        width.saturating_sub(cell.text.width()),
    ));
    match cell.tint {
        Tint::Plain => text,
        Tint::Dim => text.dimmed().to_string(),
        Tint::Cyan => text.cyan().to_string(),
        Tint::Warn => text.yellow().to_string(),
        Tint::Alert => text.red().bold().to_string(),
    }
}

/// Over `max` characters the front becomes `..` and the last `max - 2` stay:
/// the tail is what tells directories apart. Whole grapheme clusters only,
/// so Chinese text is never cut mid-character.
fn drop_head(text: &str, max: usize) -> String {
    let clusters: Vec<&str> = text.graphemes(true).collect();
    if clusters.len() <= max {
        return text.to_string();
    }
    format!("..{}", clusters[clusters.len() - (max - 2)..].concat())
}

/// The first `max` characters; over budget, `max - 3` and `...`.
fn take_chars(text: &str, max: usize) -> String {
    let clusters: Vec<&str> = text.graphemes(true).collect();
    if clusters.len() <= max {
        return text.to_string();
    }
    format!("{}...", clusters[..max - 3].concat())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tint {
    Plain,
    Dim,
    Cyan,
    Warn,
    Alert,
}

struct Cell {
    /// Plain text; the tint is applied by [`paint`].
    text: String,
    tint: Tint,
}

impl Cell {
    fn new(text: &str, tint: Tint) -> Self {
        Self {
            text: text.to_string(),
            tint,
        }
    }

    fn plain(text: String) -> Self {
        Self {
            text,
            tint: Tint::Plain,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-06T12:00:00Z".parse().expect("a valid timestamp")
    }

    fn record(session_id: &str, working: bool) -> LiveRecord {
        LiveRecord {
            session_id: Some(session_id.to_string()),
            // 35 characters: past the directory budget.
            workspace: PathBuf::from("/opt/aaaaaaaaaaaaaaaaaaaa/project-x"),
            title: Some("review PR #12".to_string()),
            model: "model-a".to_string(),
            started_at: now(),
            turn_started_at: working.then(|| now() - chrono::Duration::seconds(82)),
            context: Some((90_000, 200_000)),
            children: Vec::new(),
            updated_at: now(),
        }
    }

    fn child(agent_id: &str) -> LiveChild {
        LiveChild {
            agent_id: agent_id.to_string(),
            agent_type: "explore".to_string(),
            objective: "map render.rs".to_string(),
            model: Some("model-b".to_string()),
            started_at: now() - chrono::Duration::seconds(40),
        }
    }

    /// The frame without its color codes, so the assertions hold whether or
    /// not the test process colorizes.
    fn plain_frame(records: &[LiveRecord]) -> String {
        let mut plain = String::new();
        let frame = render_frame(records, now());
        let mut chars = frame.chars();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                chars
                    .by_ref()
                    .take_while(|next| *next != 'm')
                    .for_each(drop);
            } else {
                plain.push(ch);
            }
        }
        plain
    }

    /// Each cell of one rendered line: the display column it starts at, and
    /// its text without the padding.
    fn cells(line: &str) -> Vec<(usize, &str)> {
        let mut cells = Vec::new();
        let mut column = 0;
        let mut rest = line;
        while let Some(pad) = rest.find("  ") {
            cells.push((column, rest[..pad].trim_end()));
            rest = rest[pad..].trim_start();
            column = line[..line.len() - rest.len()].width();
        }
        cells.push((column, rest.trim_end()));
        cells
    }

    fn texts(line: &str) -> Vec<&str> {
        cells(line).into_iter().map(|(_, text)| text).collect()
    }

    #[test]
    fn drop_head_keeps_short_paths_whole_and_the_tail_of_long_ones() {
        assert_eq!(drop_head("/srv/app", 16), "/srv/app");
        assert_eq!(
            drop_head("/opt/aaaaaaaaaaaaaaaaaaaa/project-x", 16),
            "..aaaa/project-x"
        );
        assert_eq!(drop_head("", 16), "");
    }

    #[test]
    fn truncation_never_splits_a_character() {
        let long = "目录目录目录目录目录目录目录目录目录";
        assert_eq!(drop_head(long, 16), "..目录目录目录目录目录目录目录");
        assert_eq!(
            take_chars("修复 dashboard 的刷新问题并补上测试", 16),
            "修复 dashboard ..."
        );
    }

    #[test]
    fn take_chars_keeps_short_titles_and_marks_a_cut() {
        assert_eq!(take_chars("review PR #12", 16), "review PR #12");
        assert_eq!(take_chars("fix dashboard refresh", 16), "fix dashboard...");
    }

    #[test]
    fn tree_prefix_nests_a_child_under_its_session() {
        assert_eq!(tree_prefix(0), "-- ");
        assert_eq!(tree_prefix(1), " \\-- ");
        assert_eq!(tree_prefix(2), "   \\-- ");
    }

    #[test]
    fn frame_nests_children_and_marks_idle_sessions() {
        let mut parent = record("aaaaaaaa-1", true);
        parent.children = vec![child("9f8e7d6c-1"), child("c0ffee00-2")];
        let frame = plain_frame(&[parent, record("bbbbbbbb-2", false)]);
        let lines: Vec<&str> = frame.split('\n').collect();
        assert_eq!(lines.len(), 6, "title, header, three rows, one row");
        assert!(lines[0].starts_with("Running sessions: 2"));

        let parent = texts(lines[2]);
        assert_eq!(parent[0], "-- ◉ aaaaaaaa");
        assert_eq!(parent[1], "..aaaa/project-x");
        assert_eq!(parent[2], "review PR #12");
        assert_eq!(parent[3], "1m22s");
        assert_eq!(parent[4], "45% (90k/200k)");
        assert_eq!(parent[5], "model-a");

        let first_child = texts(lines[3]);
        assert_eq!(first_child[0], " \\-- ◉ 9f8e7d6c");
        assert_eq!(first_child[2], "map render.rs");
        assert_eq!(first_child[3], "40s");
        assert_eq!(first_child[4], "-", "a child's occupancy is not tracked");
        assert_eq!(first_child[5], "model-b");
        assert!(texts(lines[4])[0].starts_with(" \\-- ◉ c0ffee00"));

        let idle = texts(lines[5]);
        assert_eq!(idle[0], "-- ● bbbbbbbb");
        assert_eq!(idle[3], "-", "no turn, no elapsed");
    }

    #[test]
    fn columns_align_by_display_width_for_cjk_titles() {
        let mut cjk = record("aaaaaaaa-1", false);
        cjk.title = Some("修复 dashboard 的刷新问题并补上测试".to_string());
        let frame = plain_frame(&[cjk, record("bbbbbbbb-2", false)]);
        let rows: Vec<Vec<(usize, &str)>> = frame.split('\n').skip(1).map(cells).collect();
        assert_eq!(rows[1][2].1, "修复 dashboard ...");
        assert_eq!(rows[2][2].1, "review PR #12");

        // Every column starts at the same display column on every row. The
        // row after the Chinese title is the proof: its shorter title is
        // padded across the four cells those two characters occupy.
        for column in 1..5 {
            let starts: Vec<usize> = rows.iter().map(|row| row[column].0).collect();
            assert!(
                starts.iter().all(|start| *start == starts[0]),
                "column {column} misaligned: {starts:?}"
            );
        }
    }

    #[test]
    fn frame_without_sessions_says_so() {
        let frame = plain_frame(&[]);
        assert!(frame.starts_with("No running sessions"));
        for header in HEADERS {
            assert!(frame.contains(header), "the header keeps {header}");
        }
    }

    #[test]
    fn context_cell_reports_percent_tokens_and_level() {
        assert_eq!(context_cell(Some((90_000, 200_000))).0, "45% (90k/200k)");
        assert_eq!(
            context_cell(Some((1_200_000, 2_000_000))).0,
            "60% (1.2M/2.0M)"
        );
        assert_eq!(context_cell(None), ("-".to_string(), Tint::Dim));
        assert_eq!(
            context_cell(Some((10_000, 0))),
            ("0% (10k/0)".to_string(), Tint::Plain),
            "a zero window is unknown, not a division by zero"
        );
    }
}
