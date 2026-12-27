//! A short Markdown summary for a pull-request comment: the verdict, the counts and the top five issues.

use std::fmt::Write;

use crate::{Issue, Report, clip, plural, thousands};

const TOP: usize = 5;

fn code(s: &str) -> String {
    // Inline code cannot hold a backtick run of the same length; double them and pad.
    let s = clip(s, 120).replace('|', "\\|");
    if s.contains('`') { format!("`` {s} ``") } else { format!("`{s}`") }
}

fn cell(s: &str) -> String {
    clip(s, 140).replace('|', "\\|").replace('\n', " ")
}

/// `link` is where the full report will be (e.g. the HTML artefact), if known.
pub fn render(r: &Report, link: Option<&str>) -> String {
    let mut out = String::new();
    let icon = match r.verdict.exit_code {
        0 => "✅",
        1 => "❌",
        _ => "⚠️",
    };
    let _ = writeln!(
        out,
        "## {icon} Migration Replay: {} (exit {})\n",
        r.verdict.result.to_uppercase(),
        r.verdict.exit_code
    );
    let _ = writeln!(out, "{}\n", cell(&r.verdict.reason));
    let c = &r.counts;
    let _ = writeln!(out, "| | |\n|---|---|");
    let _ = writeln!(
        out,
        "| Traffic | {} statements · {} sessions · {} replayed on A and B |",
        thousands(c.statements),
        thousands(c.sessions),
        thousands(c.replayed)
    );
    let _ = writeln!(
        out,
        "| Fidelity | {:.2} % ({} replayer errors; minimum {:.0} %) |",
        r.fidelity * 100.0,
        thousands(c.tool_errors),
        r.fidelity_min * 100.0
    );
    if let Some(m) = &r.migration {
        let status = if m.success { "succeeded" } else { "**FAILED**" };
        let _ = writeln!(
            out,
            "| Migration | {status} in {:.1} s · {} statements · {} schema changes |",
            m.duration_s,
            m.statements,
            m.changes.len()
        );
    }
    if let Some(m) = &r.migration
        && let Some(slow) =
            m.probes.iter().filter(|p| p.blocks_writes()).max_by(|x, y| x.duration_s.total_cmp(&y.duration_s))
    {
        let _ = writeln!(
            out,
            "| DDL | {} statement(s) block writes; longest {:.1} s on {} ({}) |",
            m.probes.iter().filter(|p| p.blocks_writes()).count(),
            slow.duration_s,
            slow.table,
            crate::probe_line(slow)
        );
    }
    if let Some(l) = &r.locks {
        let _ = writeln!(out, "| Locks | {} |", cell(&l.headline()));
    }
    let t = &r.totals;
    let line = |n: usize, execs: u64| {
        format!("{n} {} ({} executions)", plural(n, "fingerprint", "fingerprints"), thousands(execs))
    };
    let _ = writeln!(out, "| Blocking | {} |", line(t.blocking_groups, t.blocking));
    let _ = writeln!(out, "| Warnings | {} |", line(t.warning_groups, t.warnings));
    if t.expected_groups > 0 {
        let _ = writeln!(out, "| Expected | {} |", line(t.expected_groups, t.expected));
    }

    let top: Vec<&Issue> = r.blocking.iter().chain(&r.warnings).take(TOP).collect();
    if !top.is_empty() {
        let _ = writeln!(out, "\n### Top issues\n");
        let _ = writeln!(out, "| Severity | Class | × | Statement | On B |\n|---|---|---|---|---|");
        for i in top {
            let b = i
                .samples
                .first()
                .map(|s| match &s.first_difference {
                    Some((ra, rb)) => cell(&format!("row ({}), A had ({})", rb.join(", "), ra.join(", "))),
                    None => cell(&s.b),
                })
                .or_else(|| i.details.first().map(|d| cell(d)))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {b} |",
                i.severity.name(),
                i.class,
                thousands(i.count),
                code(&i.fingerprint)
            );
        }
    }
    if let Some(link) = link {
        let _ = writeln!(out, "\nFull report: {link}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use crate::{Options, build};
    use mr_replay::Class;

    #[test]
    fn summary_lists_top_issues() {
        let g = group(
            Class::ErrorNew,
            "SELECT a|b FROM t",
            rows(&["x"], &[]),
            error(1054, "Unknown column 'a' in 'field list'"),
            3,
        );
        let md = render(&build(&summary(vec![g]), None, None, None, &Options::default(), "t"), Some("report.html"));
        assert!(md.starts_with("## ❌ Migration Replay: FAIL (exit 1)"), "{md}");
        assert!(md.contains("| blocking | error_new | 3 | `select a \\| b from t` | ERROR 1054"), "{md}");
        assert!(md.ends_with("Full report: report.html\n"));
    }
}
