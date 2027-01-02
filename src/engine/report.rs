//! Outcome classification and machine-readable and terminal reports.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::error::Result;
use crate::model::{BulkSummary, ToolResult};
use crate::redact::sanitize_and_redact;
use crate::versions::{channel_vercmp, version_is_greater};

use super::{CheckReport, RunReport};

pub const RUN_SCHEMA: &str = "aiup-run-v1";
pub const CHECK_SCHEMA: &str = "aiup-check-v1";
pub const PLAN_SCHEMA: &str = "aiup-plan-v1";

pub fn remap_result(
    result: &str,
    channel: &str,
    before: &str,
    after: &str,
    bulk: Option<&BulkSummary>,
) -> String {
    if !matches!(result, "completed" | "updated" | "self-updated") {
        return result.to_owned();
    }
    if let Some(bulk) = bulk {
        return if bulk.failed > 0 {
            "failed"
        } else if bulk.updated > 0 {
            "updated"
        } else {
            "unchanged"
        }.into();
    }
    let unknown = |v: &str| matches!(v, "" | "unknown" | "unverified" | "not installed");
    if unknown(after) {
        return "unverified".into();
    }
    if result == "self-updated" && before == after {
        return "self-updated".into();
    }
    if unknown(before) {
        return if before == "not installed" { "installed" } else { "unverified" }.into();
    }
    if before == after {
        return "unchanged".into();
    }
    if matches!(channel, "pacman" | "aur" | "apt" | "dnf" | "zypper") {
        return match channel_vercmp(channel, after, before) {
            Ordering::Greater if result == "self-updated" => "self-updated",
            Ordering::Greater => "updated",
            Ordering::Equal => "unchanged",
            Ordering::Less => "downgraded",
        }.into();
    }
    if version_is_greater(after, before) {
        return if result == "self-updated" { "self-updated" } else { "updated" }.into();
    }
    if version_is_greater(before, after) {
        return "downgraded".into();
    }
    "unchanged".into()
}

pub fn is_quiet_unchanged(row: &ToolResult) -> bool {
    !row.warning && matches!(row.result.as_str(), "unchanged" | "self-updated")
}

pub fn has_real_warning(output: &str) -> bool {
    step_has_warning(output, false)
}

pub(super) fn step_has_warning(output: &str, npm_script_policy: bool) -> bool {
    let output = crate::redact::sanitize_terminal_text(output);
    output.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        // npm is confirming that the command-line policy took precedence.
        if npm_script_policy && line == "npm warn install-scripts .npmrc allow-scripts setting is being ignored because --allow-scripts was passed on the command line" {
            return false;
        }
        if line.starts_with("npm warn deprecated") || line.starts_with("npm warning deprecated")
            || line.contains("npm notice") || line.contains("no warnings")
        {
            return false;
        }
        line.starts_with("warning") || line.starts_with("warn:")
            || line.starts_with("npm warn") || line.contains(" warning:")
            || line.contains("ignored build scripts") || line.contains("provenance verification failed")
    })
}

pub(crate) fn tally<'a>(results: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for result in results {
        *counts.entry(result.to_owned()).or_default() += 1;
    }
    counts
}

pub fn render_run_json(report: &RunReport) -> Result<String> {
    let mut document = serde_json::to_value(report)?;
    document["schema"] = RUN_SCHEMA.into();
    Ok(serde_json::to_string_pretty(&document)? + "\n")
}

pub fn render_check_json(report: &CheckReport) -> Result<String> {
    let mut document = serde_json::to_value(report)?;
    document["schema"] = if report.mode == "plan" { PLAN_SCHEMA } else { CHECK_SCHEMA }.into();
    Ok(serde_json::to_string_pretty(&document)? + "\n")
}

pub fn render_run_table(report: &RunReport, color: bool, show_unchanged: bool) -> String {
    let rows = report.tools.iter()
        .filter(|row| show_unchanged || !is_quiet_unchanged(row))
        .map(|row| [
            row.tool.clone(), row.channel.clone(), row.result.clone(), row.before.clone(),
            row.after.clone(), note(&row.note, row.warning),
        ]).collect();
    let mut text = table(["Tool", "Channel", "Result", "Before", "After", "Note"], rows, color);
    if !report.note.is_empty() {
        let _ = writeln!(text, "{}", sanitize_and_redact(&report.note));
    }
    if report.freed_bytes > 0 {
        let _ = writeln!(text, "Freed {} from caches.", format_bytes(report.freed_bytes));
    }
    if let Some(status) = &report.reboot {
        if status.needed {
            let _ = writeln!(text, "Reboot needed. {}", sanitize_and_redact(&status.reason));
        }
        if !status.services.is_empty() {
            let _ = writeln!(text, "Services to restart: {}", sanitize_and_redact(&status.services.join(", ")));
        }
    }
    system_lines(&mut text, &report.system_updates);
    summary(&mut text, &report.counts, report.duration, report.interrupted);
    text
}

pub fn render_check_table(report: &CheckReport, color: bool, show_unchanged: bool) -> String {
    let rows = report.tools.iter()
        .filter(|row| {
            show_unchanged
                || !matches!(row.result.as_str(), "unchanged" | "self-updated")
                || row.warning
                || row.hint.is_some()
        })
        .map(|row| {
            let mut details = note(&row.note, row.warning);
            if let Some(hint) = &row.hint {
                if !details.is_empty() { details.push(' '); }
                details.push_str(hint);
            }
            if let Some(link) = &row.release_notes {
                if !details.is_empty() { details.push(' '); }
                details.push_str(link);
            }
            [row.tool.clone(), row.channel.clone(), row.result.clone(), row.installed.clone(), row.latest.clone(), details]
        }).collect();
    let mut text = table(["Tool", "Channel", "Result", "Installed", "Latest", "Note"], rows, color);
    system_lines(&mut text, &report.system_updates);
    summary(&mut text, &report.counts, report.duration, report.interrupted);
    text
}

fn note(text: &str, warning: bool) -> String {
    if warning { format!("! {text}") } else { text.to_owned() }
}

fn table(headers: [&str; 6], mut rows: Vec<[String; 6]>, color: bool) -> String {
    let mut widths = headers.map(str::len);
    for row in &mut rows {
        for (index, value) in row.iter_mut().enumerate() {
            *value = sanitize_and_redact(value).split_whitespace().collect::<Vec<_>>().join(" ");
            if index < 5 { widths[index] = widths[index].max(value.chars().count()); }
        }
    }
    let mut text = String::new();
    let mut line = |row: [&str; 6], header: bool| {
        for (index, value) in row.into_iter().enumerate() {
            let style = if header { "1" } else if index == 2 {
                match value {
                    "failed" | "downgraded" | "cancelled" => "31",
                    "deferred" | "unverified" | "pending" => "33",
                    "updated" | "installed" | "removed" | "cleaned" | "self-updated" | "available" => "32",
                    _ => "0",
                }
            } else { "0" };
            if color && style != "0" {
                let _ = write!(text, "\x1b[{style}m{value}\x1b[0m");
            } else {
                text.push_str(value);
            }
            if index < 5 {
                text.extend(std::iter::repeat_n(' ', widths[index].saturating_sub(value.chars().count()) + 2));
            }
        }
        text.push('\n');
    };
    line(headers, true);
    for row in &rows {
        line(std::array::from_fn(|index| row[index].as_str()), false);
    }
    text
}

fn system_lines(text: &mut String, summaries: &[crate::model::SystemUpdateSummary]) {
    for summary in summaries {
        if summary.count == 0 && !summary.note.is_empty() {
            let _ = writeln!(text, "{}: system updates unknown. {}",
                sanitize_and_redact(&summary.manager), sanitize_and_redact(&summary.note));
            continue;
        }
        let _ = writeln!(text, "{}: {} system updates. {}",
            sanitize_and_redact(&summary.manager), summary.count, sanitize_and_redact(&summary.note));
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes == 1 {
        "1 byte".into()
    } else {
        format!("{bytes} bytes")
    }
}

fn summary(text: &mut String, counts: &BTreeMap<String, usize>, seconds: u64, interrupted: bool) {
    let parts: Vec<_> = counts.iter().map(|(state, count)| format!("{count} {}", sanitize_and_redact(state))).collect();
    if !parts.is_empty() {
        let _ = writeln!(text, "{}", parts.join(", "));
    }
    let status = if interrupted { "Interrupted" } else { "Finished" };
    let _ = writeln!(text, "{status} in {seconds}s.");
}
