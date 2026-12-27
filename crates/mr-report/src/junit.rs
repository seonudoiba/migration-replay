//! JUnit XML: one test case per divergence group (and one each for the migration and the replay's fidelity), so CI
//! systems show blocking divergences as failed tests. Expected divergences are skipped tests.

use std::fmt::Write;

use mr_replay::Severity;

use crate::{Issue, Report, clip, thousands};

pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // XML 1.0 cannot hold most control characters, even escaped.
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\r' | '\t') => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}

fn details(i: &Issue) -> String {
    let mut s = format!("{} × {}\n{}\n", i.class, thousands(i.count), i.fingerprint);
    if let Some(c) = &i.caused_by {
        let _ = writeln!(s, "possibly caused by {} on {}: {}", c.class.name(), c.table, c.fingerprint);
    }
    for d in &i.details {
        let _ = writeln!(s, "  {d}");
    }
    for x in &i.samples {
        let _ = writeln!(s, "\nsession {} #{} at {:.3} s", x.session, x.seq, x.t_s);
        if let Some(sql) = &x.sql {
            let _ = writeln!(s, "  SQL: {}", clip(sql, 2000));
        }
        let _ = writeln!(s, "  A: {}\n  B: {}", x.a, x.b);
        if let Some((a, b)) = &x.first_difference {
            let _ = writeln!(s, "  first differing row  A: ({})  B: ({})", a.join(", "), b.join(", "));
        }
    }
    s
}

pub fn render(r: &Report) -> String {
    struct Case {
        name: String,
        class: String,
        failure: Option<(String, String)>,
        skipped: Option<String>,
        out: Option<String>,
    }
    let mut cases = Vec::new();
    for i in r.blocking.iter().chain(&r.warnings).chain(&r.infos).chain(&r.expected) {
        let name = clip(&i.fingerprint, 200);
        let failure = (i.expected.is_none() && i.severity == Severity::Blocking).then(|| {
            (
                format!(
                    "{} × {}: {}",
                    i.class,
                    i.count,
                    i.samples.first().map(|s| s.b.as_str()).or(i.details.first().map(String::as_str)).unwrap_or("")
                ),
                details(i),
            )
        });
        let skipped = i.expected.as_ref().map(|why| format!("expected: {why}"));
        let out = (failure.is_none()).then(|| details(i));
        cases.push(Case { name, class: format!("mreplay.{}", i.class), failure, skipped, out });
    }
    if let Some(m) = &r.migration {
        cases.push(Case {
            name: format!("migration on shadow {}", m.shadow),
            class: "mreplay.migration".into(),
            failure: (!m.success).then(|| (m.failure.clone().unwrap_or_else(|| "failed".into()), m.changes.join("\n"))),
            skipped: None,
            out: m.success.then(|| format!("{:.1} s\n{}", m.duration_s, m.changes.join("\n"))),
        });
    }
    cases.push(Case {
        name: "replay fidelity".into(),
        class: "mreplay.replay".into(),
        failure: (r.verdict.exit_code == 3)
            .then(|| (r.verdict.reason.clone(), r.first_tool_error.clone().unwrap_or_default())),
        skipped: None,
        out: Some(format!(
            "{:.2} % of {} replayed statements without replayer errors",
            r.fidelity * 100.0,
            thousands(r.counts.replayed)
        )),
    });

    let failures = cases.iter().filter(|c| c.failure.is_some()).count();
    let skipped = cases.iter().filter(|c| c.skipped.is_some()).count();
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        x,
        "<testsuites name=\"mreplay\" tests=\"{n}\" failures=\"{failures}\" skipped=\"{skipped}\" time=\"{t:.3}\">",
        n = cases.len(),
        t = r.duration_s
    );
    let _ = writeln!(
        x,
        "  <testsuite name=\"migration replay\" tests=\"{n}\" failures=\"{failures}\" skipped=\"{skipped}\" errors=\"0\" time=\"{t:.3}\" timestamp=\"{ts}\">",
        n = cases.len(),
        t = r.duration_s,
        ts = xml_escape(&r.generated_at)
    );
    for c in &cases {
        let _ = write!(x, "    <testcase classname=\"{}\" name=\"{}\"", xml_escape(&c.class), xml_escape(&c.name));
        if c.failure.is_none() && c.skipped.is_none() && c.out.is_none() {
            x.push_str("/>\n");
            continue;
        }
        x.push_str(">\n");
        if let Some((msg, body)) = &c.failure {
            let _ = writeln!(
                x,
                "      <failure message=\"{}\" type=\"{}\">{}</failure>",
                xml_escape(&clip(msg, 500)),
                xml_escape(&c.class),
                xml_escape(body)
            );
        }
        if let Some(why) = &c.skipped {
            let _ = writeln!(x, "      <skipped message=\"{}\"/>", xml_escape(&clip(why, 500)));
        }
        if let Some(out) = &c.out {
            let _ = writeln!(x, "      <system-out>{}</system-out>", xml_escape(out));
        }
        x.push_str("    </testcase>\n");
    }
    x.push_str("  </testsuite>\n</testsuites>\n");
    x
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::*;
    use crate::{Expect, Options, build};
    use mr_replay::Class;

    #[test]
    fn failures_and_skips() {
        let bad = group(
            Class::ErrorNew,
            "SELECT \"<x>\" FROM t",
            rows(&["x"], &[]),
            error(1146, "Table 't' doesn't exist"),
            2,
        );
        let ok = group(Class::ErrorNew, "SELECT old FROM u", rows(&["x"], &[]), error(1054, "Unknown column 'old'"), 1);
        let opts = Options {
            expect: vec![Expect::FingerprintErrors {
                fingerprint: "SELECT old FROM u".into(),
                common: Default::default(),
            }],
            ..Options::default()
        };
        let x = render(&build(&summary(vec![bad, ok]), None, None, None, &opts, "2027-01-01T00:00:00Z"));
        assert!(x.contains("tests=\"3\" failures=\"1\" skipped=\"1\""), "{x}");
        assert!(x.contains("name=\"select ? from t\""), "{x}");
        assert!(x.contains("Table &#39;t&#39; doesn&#39;t exist"), "{x}");
        assert!(x.contains("<skipped message=\"expected: errors expected for this statement\"/>"), "{x}");
    }
}
