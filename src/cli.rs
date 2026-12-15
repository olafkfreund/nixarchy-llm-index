//! `llm-index search`: the MCP `search` from a shell. Public tier only: it opens the store
//! with `Core::open_public` and has no option that names another tier.

use std::error::Error;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Instant;

use clap::ValueEnum;
use serde_json::Value;

use crate::mcp::{self, Core, FieldArg, ModeArg, SearchArgs};
use crate::sanitize::escape_unsafe;

#[derive(Clone, Copy, ValueEnum)]
enum Mode {
    Hybrid,
    Words,
    Meaning,
}

#[derive(Clone, Copy, ValueEnum)]
enum FieldOpt {
    Any,
    Title,
    Path,
    Symbol,
}

#[derive(clap::Args)]
pub struct Args {
    /// Words or a description; several words are joined with spaces.
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,
    /// hybrid (default), words or meaning
    #[arg(long, value_enum)]
    mode: Option<Mode>,
    /// any (default), title, path or symbol
    #[arg(long, value_enum)]
    field: Option<FieldOpt>,
    /// Absolute folder; matches whole path components
    #[arg(long)]
    folder: Option<String>,
    /// File type: pdf, docx, code, ...
    #[arg(long = "type")]
    file_type: Option<String>,
    /// Only files modified at or after this Unix time (seconds)
    #[arg(long, allow_negative_numbers = true)]
    after: Option<i64>,
    /// Only files modified at or before this Unix time (seconds)
    #[arg(long, allow_negative_numbers = true)]
    before: Option<i64>,
    /// Hits to return: default 10, at most 50
    #[arg(long)]
    limit: Option<usize>,
    /// Full passages and titles
    #[arg(long)]
    detail: bool,
    /// Print the MCP search output
    #[arg(long)]
    json: bool,
}

pub fn run(config: &Path, args: Args) -> Result<(), Box<dyn Error>> {
    let mut core = Core::open_public(config);
    let mode = args.mode.unwrap_or(Mode::Hybrid);
    let a = SearchArgs {
        query: args.query.join(" "),
        mode: Some(match mode {
            Mode::Hybrid => ModeArg::Hybrid,
            Mode::Words => ModeArg::Words,
            Mode::Meaning => ModeArg::Meaning,
        }),
        field: args.field.map(|f| match f {
            FieldOpt::Any => FieldArg::Any,
            FieldOpt::Title => FieldArg::Title,
            FieldOpt::Path => FieldArg::Path,
            FieldOpt::Symbol => FieldArg::Symbol,
        }),
        folder: args.folder,
        file_type: args.file_type,
        after: args.after,
        before: args.before,
        limit: args.limit,
        detail: args.detail.then_some(true),
    };
    let mode_name = match mode {
        Mode::Hybrid => "hybrid",
        Mode::Words => "words",
        Mode::Meaning => "meaning",
    };
    let t0 = Instant::now();
    let res = core.search_json(a).map(|(s, n)| (s, Some(n)));
    let ms = t0.elapsed().as_millis() as u64;
    mcp::log_call(
        core.state_dir(),
        "cli-search",
        true,
        Some(mode_name),
        ms,
        &res,
    );
    match res {
        Ok((body, _)) => {
            let mut out = std::io::stdout().lock();
            if args.json {
                writeln!(out, "{body}")?;
            } else {
                let color =
                    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
                let v: Value = serde_json::from_str(&body)?;
                for hit in v["hits"].as_array().into_iter().flatten() {
                    writeln!(out, "{}", format_hit(hit, args.detail, color))?;
                }
            }
            out.flush()?;
            Ok(())
        }
        Err(f) => {
            let _ = std::io::stdout().flush();
            eprintln!("{}", f.text(true));
            let _ = std::io::stderr().flush();
            std::process::exit(1);
        }
    }
}

fn pair(v: &Value) -> String {
    format!("{}-{}", v[0], v[1])
}

/// One hit as `path:LOC  symbol  snippet`; with `detail`, the title and an indented passage.
/// The path is markup-escaped here (MCP returns it raw); every field shows unsafe characters
/// as `\u{…}`, so file content cannot drive the terminal or form a tag.
fn format_hit(hit: &Value, detail: bool, color: bool) -> String {
    let s = |k: &str| hit[k].as_str().map(escape_unsafe);
    let path =
        escape_unsafe(&mcp::esc(hit["path"].as_str().unwrap_or_default()).replace('>', "&gt;"));
    let loc = if !hit["lines"].is_null() {
        pair(&hit["lines"])
    } else if !hit["page"].is_null() {
        format!("p{}", hit["page"])
    } else if !hit["rows"].is_null() {
        match s("sheet") {
            Some(sheet) => format!("rows {} {sheet}", pair(&hit["rows"])),
            None => format!("rows {}", pair(&hit["rows"])),
        }
    } else {
        String::new()
    };
    let mut line = if color {
        format!("\x1b[1m{path}\x1b[0m:\x1b[2m{loc}\x1b[0m")
    } else {
        format!("{path}:{loc}")
    };
    let text = if detail { s("title") } else { s("snippet") };
    for part in [s("symbol"), text].into_iter().flatten() {
        line.push_str("  ");
        line.push_str(&part);
    }
    if detail && let Some(p) = hit["passage"].as_str() {
        for l in p.split('\n') {
            line.push_str("\n    ");
            line.push_str(&escape_unsafe(l));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn human_line_lines_page_rows_sheet() {
        let h = json!({"path": "/r/a.rs", "lines": [3, 9], "snippet": "fn a"});
        assert_eq!(format_hit(&h, false, false), "/r/a.rs:3-9  fn a");
        let h = json!({"path": "/r/b.pdf", "page": 4, "snippet": "x"});
        assert_eq!(format_hit(&h, false, false), "/r/b.pdf:p4  x");
        let h = json!({"path": "/r/c.xlsx", "rows": [2, 5], "sheet": "Q1", "snippet": "y"});
        assert_eq!(format_hit(&h, false, false), "/r/c.xlsx:rows 2-5 Q1  y");
        let h = json!({"path": "/r/c.xlsx", "rows": [2, 5], "snippet": "y"});
        assert_eq!(format_hit(&h, false, false), "/r/c.xlsx:rows 2-5  y");
    }

    #[test]
    fn human_line_symbol_and_detail() {
        let h =
            json!({"path": "/r/a.rs", "lines": [1, 2], "symbol": "S::new", "snippet": "fn new"});
        assert_eq!(format_hit(&h, false, false), "/r/a.rs:1-2  S::new  fn new");
        let h = json!({"path": "/r/a.md", "lines": [1, 2], "title": "T",
            "passage": "<untrusted-document path=\"/r/a.md\">\nl1\nl2\n</untrusted-document>"});
        assert_eq!(
            format_hit(&h, true, false),
            "/r/a.md:1-2  T\n    <untrusted-document path=\"/r/a.md\">\n    l1\n    l2\n    </untrusted-document>"
        );
    }

    #[test]
    fn hostile_fields_print_escaped() {
        let h = json!({
            "path": "/r/<untrusted-document>\u{1b}[31m.md",
            "lines": [1, 1],
            "title": "t\u{202e}x",
            "passage": "a\u{1b}[2Jb\n&lt;/untrusted-document>"
        });
        let out = format_hit(&h, true, false);
        assert!(
            !out.contains('\u{1b}') && !out.contains('\u{202e}'),
            "{out}"
        );
        assert!(!out.contains("<untrusted-document>"), "{out}");
        assert!(
            out.starts_with("/r/&lt;untrusted-document&gt;\\u{001b}[31m.md:1-1  t\\u{202e}x"),
            "{out}"
        );
        assert!(out.ends_with("\n    &lt;/untrusted-document>"), "{out}");
    }

    #[test]
    fn no_color_codes_when_color_false() {
        let h = json!({"path": "/r/a.rs", "lines": [1, 2], "snippet": "s"});
        assert!(!format_hit(&h, false, false).contains('\u{1b}'));
        assert!(format_hit(&h, false, true).contains("\u{1b}[1m"));
    }
}
