//! A self-contained HTML report: one file, no scripts or external resources, readable in light and dark mode.

use std::fmt::Write;

use crate::junit::xml_escape as esc;
use crate::{Issue, Report, plural, thousands};

const STYLE: &str = r#"
:root { --bg:#fff; --fg:#1d1f23; --muted:#5d6470; --line:#e3e6ea; --card:#f7f8fa; --code:#f1f3f5;
  --block:#b42318; --block-bg:#fdecea; --warn:#9a6700; --warn-bg:#fff6dd; --info:#3559b7; --info-bg:#eaf0fd;
  --ok:#1a7f37; --ok-bg:#e6f4ea; --exp:#6b5bb5; --exp-bg:#f0edfb; }
@media (prefers-color-scheme: dark) { :root { --bg:#15171a; --fg:#e6e8eb; --muted:#9aa1ab; --line:#2c3036;
  --card:#1c1f23; --code:#23272d; --block:#ff8a80; --block-bg:#3a1d1b; --warn:#f2c14e; --warn-bg:#352c16;
  --info:#8fb0ff; --info-bg:#1d2740; --ok:#6fd08c; --ok-bg:#16301f; --exp:#b7a8ff; --exp-bg:#29243d; } }
* { box-sizing: border-box; }
body { margin:0; background:var(--bg); color:var(--fg); font:15px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif; }
main { max-width:1100px; margin:0 auto; padding:32px 24px 64px; }
h1 { font-size:24px; margin:0 0 4px; } h2 { font-size:18px; margin:36px 0 12px; padding-bottom:6px; border-bottom:1px solid var(--line); }
.muted { color:var(--muted); } code, pre { font:13px/1.45 ui-monospace,SFMono-Regular,Consolas,monospace; }
pre { background:var(--code); padding:10px 12px; border-radius:6px; overflow-x:auto; white-space:pre-wrap; word-break:break-word; margin:6px 0; }
.verdict { display:flex; gap:16px; align-items:center; padding:16px 20px; border-radius:10px; margin:20px 0; }
.verdict b { font-size:20px; } .pass { background:var(--ok-bg); color:var(--ok); }
.fail { background:var(--block-bg); color:var(--block); } .inconclusive { background:var(--warn-bg); color:var(--warn); }
.stats { display:grid; grid-template-columns:repeat(auto-fit,minmax(170px,1fr)); gap:12px; }
.stat { background:var(--card); border:1px solid var(--line); border-radius:8px; padding:12px 14px; }
.stat .n { font-size:22px; font-weight:600; font-variant-numeric:tabular-nums; } .stat .l { color:var(--muted); font-size:13px; }
table { border-collapse:collapse; width:100%; } td, th { text-align:left; padding:6px 8px; border-bottom:1px solid var(--line); vertical-align:top; }
th { color:var(--muted); font-weight:500; font-size:13px; }
.issue { border:1px solid var(--line); border-radius:8px; margin:10px 0; background:var(--card); }
.issue > summary { cursor:pointer; padding:10px 14px; display:flex; gap:10px; align-items:baseline; flex-wrap:wrap; }
.issue > div { padding:0 14px 12px; }
.tag { font-size:12px; font-weight:600; padding:1px 8px; border-radius:10px; white-space:nowrap; }
.blocking { background:var(--block-bg); color:var(--block); } .warning { background:var(--warn-bg); color:var(--warn); }
.info { background:var(--info-bg); color:var(--info); } .expected { background:var(--exp-bg); color:var(--exp); }
.count { font-variant-numeric:tabular-nums; color:var(--muted); } .fp { flex:1 1 400px; min-width:0; overflow-wrap:anywhere; }
.sample { border-top:1px dashed var(--line); padding-top:8px; margin-top:8px; }
.ab { display:grid; grid-template-columns:28px 1fr; gap:2px 8px; } .ab .k { color:var(--muted); font-weight:600; }
.note { color:var(--muted); font-size:13px; margin:4px 0; }
.details { margin:6px 0; padding-left:20px; } .num { text-align:right; font-variant-numeric:tabular-nums; white-space:nowrap; }
.bad { color:var(--block); font-weight:600; } svg.tl { width:100%; height:90px; background:var(--card); border:1px solid var(--line); border-radius:6px; }
"#;

fn stat(out: &mut String, n: &str, label: &str) {
    let _ =
        write!(out, "<div class=\"stat\"><div class=\"n\">{}</div><div class=\"l\">{}</div></div>", esc(n), esc(label));
}

fn rows_table(out: &mut String, rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    out.push_str("<table>");
    for r in rows {
        out.push_str("<tr>");
        for v in r {
            let _ = write!(out, "<td><code>{}</code></td>", esc(v));
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
}

fn issue(out: &mut String, i: &Issue, open: bool) {
    let (tag_class, tag) = match &i.expected {
        Some(_) => ("expected", "expected"),
        None => (i.severity.name(), i.severity.name()),
    };
    let _ = write!(
        out,
        "<details class=\"issue\"{}><summary><span class=\"tag {tag_class}\">{tag}</span><b>{}</b><span class=\"count\">× {}</span><code class=\"fp\">{}</code></summary><div>",
        if open { " open" } else { "" },
        esc(&i.class),
        thousands(i.count),
        esc(&i.fingerprint)
    );
    if let Some(why) = &i.expected {
        let _ = write!(out, "<p class=\"note\">Expected: {}</p>", esc(why));
    }
    if let Some(c) = &i.caused_by {
        let _ = write!(
            out,
            "<p class=\"note\">Possibly a consequence of an earlier divergent write to <code>{}</code>: {} on <code>{}</code></p>",
            esc(&c.table),
            esc(c.class.name()),
            esc(&c.fingerprint)
        );
    }
    if !i.tables.is_empty() {
        let _ = write!(out, "<p class=\"note\">Tables: {}</p>", esc(&i.tables.join(", ")));
    }
    if !i.details.is_empty() {
        out.push_str("<ul class=\"details\">");
        for d in &i.details {
            let _ = write!(out, "<li>{}</li>", esc(d));
        }
        out.push_str("</ul>");
    }
    for s in &i.samples {
        let _ = write!(
            out,
            "<div class=\"sample\"><div class=\"note\">Session {} · statement {} · {:.3} s into the capture</div>",
            s.session, s.seq, s.t_s
        );
        if let Some(sql) = &s.sql {
            let _ = write!(out, "<pre>{}</pre>", esc(sql));
        }
        let _ = write!(
            out,
            "<div class=\"ab\"><span class=\"k\">A</span><code>{}</code><span class=\"k\">B</span><code>{}</code></div>",
            esc(&s.a),
            esc(&s.b)
        );
        if let Some((a, b)) = &s.first_difference {
            out.push_str("<p class=\"note\">First differing row</p>");
            rows_table(out, &[a.clone(), b.clone()]);
        } else if !s.a_rows.is_empty() && s.a_rows == s.b_rows {
            out.push_str("<p class=\"note\">Sampled rows are equal; the difference is further into the result.</p>");
        }
        out.push_str("</div>");
    }
    out.push_str("</div></details>");
}

fn section(out: &mut String, title: &str, intro: &str, issues: &[Issue], open: bool) {
    if issues.is_empty() {
        return;
    }
    let execs: u64 = issues.iter().map(|i| i.count).sum();
    let _ = write!(
        out,
        "<h2>{} <span class=\"muted\">· {} {} · {} executions</span></h2><p class=\"muted\">{}</p>",
        esc(title),
        issues.len(),
        plural(issues.len(), "fingerprint", "fingerprints"),
        thousands(execs),
        esc(intro)
    );
    for (n, i) in issues.iter().enumerate() {
        issue(out, i, open && n < 5);
    }
}

pub fn render(r: &Report) -> String {
    let mut o = String::with_capacity(64 * 1024);
    let _ = write!(
        o,
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Migration Replay: {}</title><style>{STYLE}</style></head><body><main>",
        esc(&r.verdict.result.to_uppercase())
    );
    o.push_str("<h1>Migration Replay report</h1>");
    let _ = write!(o, "<div class=\"muted\">Generated {} · mreplay {}", esc(&r.generated_at), esc(&r.tool_version));
    if let Some(run) = &r.run {
        let _ = write!(
            o,
            " · traffic <code>{}</code> · A = <code>{}</code>, B = <code>{}</code> · mode {} · cut {}",
            esc(&run.traffic),
            esc(&run.a),
            esc(&run.b),
            esc(&run.mode),
            esc(&run.cut)
        );
    }
    o.push_str("</div>");
    let _ = write!(
        o,
        "<div class=\"verdict {}\"><b>{}</b><span>exit {} · {}</span></div>",
        esc(&r.verdict.result),
        esc(&r.verdict.result.to_uppercase()),
        r.verdict.exit_code,
        esc(&r.verdict.reason)
    );

    let c = &r.counts;
    let t = &r.totals;
    o.push_str("<div class=\"stats\">");
    stat(&mut o, &thousands(c.statements), "statements in the traffic");
    stat(&mut o, &thousands(c.replayed), "replayed on A and B");
    stat(&mut o, &thousands(c.identical), "identical answers");
    stat(&mut o, &format!("{:.2} %", r.fidelity * 100.0), "fidelity (no replayer error)");
    stat(&mut o, &thousands(t.blocking), &format!("blocking ({} fingerprints)", t.blocking_groups));
    stat(&mut o, &thousands(t.warnings), &format!("warnings ({} fingerprints)", t.warning_groups));
    stat(&mut o, &thousands(t.expected), &format!("expected ({} fingerprints)", t.expected_groups));
    stat(&mut o, &format!("{:.0} s", r.duration_s), &format!("replay time ({:.0} statements/s)", r.statements_per_s));
    o.push_str("</div>");
    let _ = write!(
        o,
        "<p class=\"note\">Skipped: {} already in the snapshot, {} writes (reads only), {} catalog/SHOW. {} sessions.</p>",
        thousands(c.skipped_before_snapshot),
        thousands(c.skipped_reads_only),
        thousands(c.excluded),
        thousands(c.sessions)
    );
    if let Some(e) = &r.first_tool_error {
        let _ = write!(o, "<p class=\"note\">First replayer error: <code>{}</code></p>", esc(e));
    }
    if r.redacted {
        o.push_str("<p class=\"note\">Sample values are redacted (kind and length only); statements are shown as fingerprints.</p>");
    }

    if let Some(m) = &r.migration {
        let _ = write!(
            o,
            "<h2>Migration <span class=\"muted\">· shadow {} · {} in {:.1} s</span></h2>",
            esc(&m.shadow),
            if m.success { "succeeded" } else { "FAILED" },
            m.duration_s
        );
        if let Some(f) = &m.failure {
            let _ = write!(o, "<pre>{}</pre>", esc(f));
        }
        let counts: Vec<String> = m.counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        let _ = write!(o, "<p class=\"note\">{} statements ({})</p>", m.statements, esc(&counts.join(", ")));
        if !m.changes.is_empty() {
            let _ = write!(o, "<p><b>Schema changes</b></p><pre>{}</pre>", esc(&m.changes.join("\n")));
        }
        if !m.probes.is_empty() {
            o.push_str("<p><b>DDL</b> <span class=\"muted\">(algorithm MySQL picks, from the probe; time on the full-size copy, approximate)</span></p><table><tr><th class=\"num\">Seconds</th><th>Algorithm</th><th class=\"num\">Rows</th><th>Statement</th></tr>");
            for p in &m.probes {
                let line = crate::probe_line(p);
                let class = if p.blocks_writes() { " class=\"bad\"" } else { "" };
                let _ = write!(
                    o,
                    "<tr><td class=\"num\">{:.2}</td><td{class}>{}</td><td class=\"num\">{}</td><td><code>{}</code></td></tr>",
                    p.duration_s,
                    esc(&line),
                    p.table_rows.map(thousands).unwrap_or_default(),
                    esc(&crate::clip(&p.sql.split_whitespace().collect::<Vec<_>>().join(" "), 160))
                );
            }
            o.push_str("</table>");
        } else if !m.slowest_ddl.is_empty() {
            o.push_str("<p><b>Slowest DDL</b> <span class=\"muted\">(approximate)</span></p><table><tr><th>Seconds</th><th>Statement</th></tr>");
            for (s, sql) in &m.slowest_ddl {
                let _ = write!(o, "<tr><td>{s:.2}</td><td><code>{}</code></td></tr>", esc(sql));
            }
            o.push_str("</table>");
        }
    }

    if let Some(l) = &r.locks {
        locks(&mut o, l);
    }
    performance(&mut o, r);

    section(
        &mut o,
        "Blocking",
        "Answers on B that would break the application, or migration steps that would stall production: these fail the run.",
        &r.blocking,
        true,
    );
    section(&mut o, "Warnings", "Differences to review; they do not fail the run.", &r.warnings, false);
    section(&mut o, "Expected", "Divergences the expectations account for.", &r.expected, false);
    section(&mut o, "Info", "Harmless or improved behaviour on B.", &r.infos, false);
    if r.blocking.is_empty() && r.warnings.is_empty() && r.expected.is_empty() && r.infos.is_empty() {
        o.push_str("<h2>Findings</h2><p>None: every replayed statement got the same answer on A and B, and nothing in the migration or its performance was flagged.</p>");
    }
    o.push_str("</main></body></html>\n");
    o
}

fn performance(o: &mut String, r: &Report) {
    if r.latency.is_empty() {
        return;
    }
    o.push_str("<h2>Performance <span class=\"muted\">· largest increases in total time on B</span></h2>");
    let _ = write!(
        o,
        "<p class=\"note\">{} {} with a worse plan on B; {} could not be explained. Latency is measured per statement on each shadow; under lockstep both run at the same time, so noise affects both alike.</p>",
        r.plans_worse,
        plural(r.plans_worse, "statement", "statements"),
        r.explain_failures
    );
    o.push_str("<table><tr><th>Statement</th><th class=\"num\">Executions</th><th class=\"num\">p95 A</th><th class=\"num\">p95 B</th><th class=\"num\">Ratio</th><th class=\"num\">Δ total</th><th class=\"num\">p</th></tr>");
    for l in &r.latency {
        let class = if l.flagged { " class=\"num bad\"" } else { " class=\"num\"" };
        let _ = write!(
            o,
            "<tr><td><code>{}</code></td><td class=\"num\">{}</td><td class=\"num\">{:.1} ms</td><td class=\"num\">{:.1} ms</td><td{class}>×{:.2}</td><td class=\"num\">{:+.2} s</td><td class=\"num\">{}</td></tr>",
            esc(&crate::clip(&l.fingerprint, 140)),
            thousands(l.count),
            l.a_p95_ms,
            l.b_p95_ms,
            l.ratio,
            l.delta_s,
            l.p_value.map(|p| format!("{p:.1e}")).unwrap_or_else(|| "–".into())
        );
    }
    o.push_str("</table>");
}

fn locks(o: &mut String, l: &mr_locks::LockReport) {
    let _ = write!(
        o,
        "<h2>Locks under traffic <span class=\"muted\">· shadow {} · migration {} at {:.1} s, {:.1} s long</span></h2>",
        esc(&l.shadow),
        if l.migration_success { "ran" } else { "FAILED" },
        l.migration_start_s,
        l.migration_end_s - l.migration_start_s
    );
    let _ = write!(o, "<p>{}</p>", esc(&l.headline()));
    let _ = write!(
        o,
        "<p class=\"note\">{} statements replayed; {} due during the migration. Errors during it: {} lock wait timeouts, {} deadlocks, {} other.</p>",
        thousands(l.replayed),
        thousands(l.statements_during),
        l.errors_during.lock_wait_timeouts,
        l.errors_during.deadlocks,
        l.errors_during.other
    );
    if let Some(e) = l.traffic_ended_s.filter(|e| *e < l.migration_end_s) {
        let _ = write!(
            o,
            "<p class=\"note\">The traffic ended at {e:.1} s, before the migration did: waits are a lower bound.</p>"
        );
    }
    // Timeline: p99 latency per second as bars, sessions waiting as red bars, the migration shaded.
    let n = l.timeline.len().max(1) as f64;
    let max_ms = l.timeline.iter().map(|b| b.p99_ms).fold(1.0, f64::max);
    let max_wait = l.timeline.iter().map(|b| b.waiting).max().unwrap_or(0).max(1) as f64;
    let _ = write!(
        o,
        "<svg class=\"tl\" viewBox=\"0 0 1000 90\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"Latency and lock waits per second\"><rect x=\"{:.1}\" y=\"0\" width=\"{:.1}\" height=\"90\" fill=\"var(--warn-bg)\"/>",
        l.migration_start_s / n * 1000.0,
        ((l.migration_end_s - l.migration_start_s) / n * 1000.0).max(1.0)
    );
    let w = 1000.0 / n;
    for b in &l.timeline {
        let x = f64::from(b.t_s) * w;
        let h = b.p99_ms / max_ms * 80.0;
        let _ = write!(
            o,
            "<rect x=\"{x:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{h:.1}\" fill=\"var(--info)\" opacity=\"0.6\"/>",
            90.0 - h,
            (w * 0.8).max(0.5)
        );
        if b.waiting > 0 {
            let hw = f64::from(b.waiting) / max_wait * 40.0;
            let _ = write!(
                o,
                "<rect x=\"{x:.1}\" y=\"0\" width=\"{:.1}\" height=\"{hw:.1}\" fill=\"var(--block)\"/>",
                (w * 0.8).max(0.5)
            );
        }
    }
    o.push_str("</svg><p class=\"note\">Blue: p99 latency per second (tallest ");
    let _ =
        write!(o, "{max_ms:.0} ms). Red: sessions waiting for a lock (most {max_wait:.0}). Shaded: the migration.</p>");
    if !l.ddl.is_empty() {
        o.push_str("<table><tr><th class=\"num\">Start</th><th class=\"num\">Seconds</th><th class=\"num\">Waiting</th><th class=\"num\">Longest wait</th><th>Statement</th></tr>");
        for d in &l.ddl {
            let class = if d.max_waiting > 0 { " class=\"num bad\"" } else { " class=\"num\"" };
            let _ = write!(
                o,
                "<tr><td class=\"num\">{:.1}</td><td class=\"num\">{:.2}</td><td{class}>{}</td><td class=\"num\">{:.1} s</td><td><code>{}</code></td></tr>",
                d.start_s,
                d.duration_s,
                d.max_waiting,
                d.longest_wait_s,
                esc(&crate::clip(&d.sql.split_whitespace().collect::<Vec<_>>().join(" "), 160))
            );
        }
        o.push_str("</table>");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use crate::{Options, build};
    use mr_replay::Class;

    #[test]
    fn escapes_and_sections() {
        let g = group(
            Class::ResultMismatch,
            "SELECT name FROM t WHERE x < 3",
            rows(&["name"], &[&["<b>"]]),
            rows(&["name"], &[&["<i>"]]),
            1,
        );
        let opts = Options { redact: false, ..Options::default() };
        let h = render(&build(&summary(vec![g]), None, None, None, &opts, "now"));
        assert!(h.contains("<code>&lt;b&gt;</code>"));
        assert!(!h.contains("<b>\"") && !h.contains("<i>"));
        assert!(h.contains("Blocking <span class=\"muted\">· 1 fingerprint"));
        let empty = render(&build(&summary(vec![]), None, None, None, &opts, "now"));
        assert!(empty.contains("every replayed statement got the same answer"));
    }
}
