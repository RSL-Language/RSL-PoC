//! Render `Diagnostic` to the terminal via ariadne. Used by the CLI.

use ariadne::{Color, Label, Report, ReportKind, Source};

use rsl_syntax::{Diagnostic, SourceMap};

pub fn render(diag: &Diagnostic, sources: &SourceMap) -> String {
    let file = sources.get(diag.primary.file);
    let name = file.path.display().to_string();
    let src = &file.contents;
    let mut out = Vec::new();

    let mut builder = Report::build(ReportKind::Error, name.clone(), diag.primary.lo as usize)
        .with_code(diag.code)
        .with_message(&diag.message)
        .with_label(
            Label::new((name.clone(), diag.primary.range()))
                .with_message(&diag.message)
                .with_color(Color::Red),
        );

    for lbl in &diag.labels {
        builder = builder.with_label(
            Label::new((name.clone(), lbl.span.range()))
                .with_message(&lbl.message)
                .with_color(Color::Yellow),
        );
    }
    for note in &diag.notes {
        builder = builder.with_note(note);
    }

    let report = builder.finish();
    report
        .write_for_stdout((name.clone(), Source::from(src.clone())), &mut out)
        .ok();
    String::from_utf8(out).unwrap_or_else(|_| format!("{}: {}", diag.code, diag.message))
}
