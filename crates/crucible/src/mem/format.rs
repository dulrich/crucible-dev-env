//! Rendering of the `crucible mem` report as a table.

use std::fmt::Write as _;

use super::{Report, Row};
use crate::table::{self, Col};

fn mib(kb: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let v = kb as f64 / 1024.0;
    format!("{v:.1} MiB")
}

/// Renders the report as text: a table (PSS, SWAP and PROCS right-aligned, widths from the
/// content) plus the unreadable-process footnote.
#[must_use]
pub fn format_report(pid: u32, r: &Report) -> String {
    let app = format!("APP (compositor pid {pid})");
    let cols = [
        Col::right("PSS"),
        Col::right("SWAP"),
        Col::right("PROCS"),
        Col::left(&app),
    ];
    let rows: Vec<&Row> = r.children.iter().chain([&r.compositor, &r.total]).collect();
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            vec![
                mib(row.pss_kb),
                mib(row.swap_kb),
                row.procs.to_string(),
                format!("{}{}", row.label, if row.unreadable { " *" } else { "" }),
            ]
        })
        .collect();
    let (header, lines) = table::layout(&cols, &cells);
    let mut out = format!("{header}\n");
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
    if rows.iter().any(|row| row.unreadable) {
        out.push_str("* some processes were unreadable or vanished and count as zero\n");
    }
    out
}
