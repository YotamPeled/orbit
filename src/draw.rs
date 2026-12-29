//! The picture an agent looks at before it says "done". The page and the picture get the same chart description and
//! use the same library; here it runs inside Orbit, only for the moment it is needed.
use crate::boards::{Shown, View};
use anyhow::{Context, Result, anyhow};
use resvg::{tiny_skia, usvg};
use std::fmt::Write;

pub const CHARTS: &str = include_str!("../assets/echarts.common.min.js");
static FONT: &[u8] = include_bytes!("../assets/LiberationSans-Regular.ttf");
const W: i32 = 1200;

/// One SVG text per chart.
fn charts(o: &[(&serde_json::Value, i32, i32)]) -> Result<Vec<String>> {
    use rquickjs::CatchResultExt; let rt = rquickjs::Runtime::new()?; rt.set_memory_limit(96 << 20); rt.set_max_stack_size(4 << 20); let c = rquickjs::Context::full(&rt)?;
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10); rt.set_interrupt_handler(Some(Box::new(move || std::time::Instant::now() > end)));
    c.with(|c| { let run = |s: String| -> Result<rquickjs::Value> { c.eval::<rquickjs::Value, _>(s).catch(&c).map_err(|e| anyhow!("the chart could not be drawn: {e}")) };
        run("globalThis.setTimeout=()=>0;globalThis.clearTimeout=()=>{};".into())?; run(CHARTS.into())?;
        o.iter().map(|(o, w, h)| { let v = run(format!("(()=>{{const c=echarts.init(null,null,{{renderer:'svg',ssr:true,width:{w},height:{h}}});c.setOption({o});const s=c.renderToSVGString();c.dispose();return s}})()"))?; v.as_string().context("no drawing")?.to_string().map_err(Into::into) }).collect() })
}
fn esc(s: &str) -> String { s.chars().filter(|c| !c.is_control()).map(|c| match c { '<' => "&lt;".into(), '>' => "&gt;".into(), '&' => "&amp;".into(), '"' => "&quot;".into(), c => c.to_string() }).collect() }
fn cut(s: &str, n: usize) -> String { if s.chars().count() > n { s.chars().take(n - 1).chain(['…']).collect() } else { s.into() } }
/// Where each panel sits: (x, y, width, height), and the full height. The page uses the same widths.
fn places(v: &[Shown]) -> (Vec<(i32, i32, i32, i32)>, i32) {
    let (mut x, mut y, mut row, mut o) = (0, 60, 0, vec![]);
    for p in v { let (w, h) = match p.view { View::Number { .. } => (W / 4, 130), View::Logs { .. } => (W, 260), _ => (W / 2, 320) }; if x + w > W || (row > 0 && row != h) { x = 0; y += row } o.push((x, y, w, h)); x += w; row = h } (o, y + row + 10)
}
pub fn picture(title: &str, about: &str, v: &[Shown]) -> Result<Vec<u8>> {
    let (at, height) = places(v); let todo: Vec<_> = v.iter().zip(&at).filter_map(|(p, a)| match &p.view { View::Chart { option } => Some((option, a.2 - 32, a.3 - 56)), _ => None }).collect();
    let mut done = if todo.is_empty() { vec![] } else { charts(&todo)? }.into_iter();
    let mut s = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{W}\" height=\"{height}\" font-family=\"Liberation Sans\"><rect width=\"100%\" height=\"100%\" fill=\"#f4f5f7\"/><text x=\"16\" y=\"28\" font-size=\"20\" fill=\"#111\">{}</text><text x=\"16\" y=\"48\" font-size=\"12\" fill=\"#666\">{}</text>", esc(title), esc(about));
    for (p, (x, y, w, h)) in v.iter().zip(&at) {
        write!(s, "<g transform=\"translate({},{})\"><rect width=\"{}\" height=\"{}\" rx=\"6\" fill=\"#fff\" stroke=\"#dfe1e6\"/><text x=\"10\" y=\"22\" font-size=\"14\" fill=\"#111\">{}</text>", x + 6, y + 6, w - 12, h - 12, esc(&cut(&p.title, (*w / 8) as usize)))?;
        let mut line = |x: i32, y: i32, size: i32, color: &str, t: &str| write!(s, "<text x=\"{x}\" y=\"{y}\" font-size=\"{size}\" fill=\"{color}\">{}</text>", esc(t));
        match &p.view {
            View::Chart { .. } => { let c = done.next().context("a drawing is missing")?; write!(s, "<g transform=\"translate(10,32)\">{c}</g>")? }
            View::Number { text } => line(10, 80, 40, "#1a7f4b", text)?,
            View::Table { columns, rows } => { let n = columns.len().max(1) as i32; let cw = (w - 32) / n; for (i, c) in columns.iter().enumerate() { line(10 + cw * i as i32, 46, 12, "#666", &cut(c, (cw / 7) as usize))? } for (r, row) in rows.iter().take(12).enumerate() { for (i, c) in row.iter().enumerate() { line(10 + cw * i as i32, 68 + 20 * r as i32, 13, "#111", &cut(c, (cw / 7) as usize))? } } if rows.len() > 12 { line(w - 120, 22, 11, "#666", &format!("{} more rows", rows.len() - 12))? } }
            View::Logs { lines } => for (i, l) in lines.iter().take(11).enumerate() { line(10, 44 + 18 * i as i32, 11, "#333", &cut(l, 190))? },
            View::Empty { why } => line(10, 60, 13, "#b42318", &cut(why, (*w / 7) as usize))?,
        }
        s.push_str("</g>");
    }
    s.push_str("</svg>");
    let font = usvg::FontdbResolver::new(|| { let mut d = usvg::fontdb::Database::new(); d.load_font_data(FONT.to_vec()); d.set_sans_serif_family("Liberation Sans"); d }); let r = usvg::Resolvers { font: &font, ..Default::default() };
    let t = usvg::Tree::from_str(&s, &usvg::Options::default(), &r).context("the picture could not be put together")?; let mut p = tiny_skia::Pixmap::new(W as u32, height as u32).context("too large")?; resvg::render(&t, tiny_skia::Transform::default(), &mut p.as_mut()); Ok(p.encode_png()?)
}

#[cfg(test)]
mod tests {
    use super::*; use serde_json::json;
    #[test] fn draws_everything() {
        let s = |t: &str, view| Shown { title: t.into(), note: String::new(), view, facts: json!({}) };
        let v = vec![s("Accounts", View::Number { text: "12".into() }), s("New accounts per day", View::Chart { option: crate::boards::bars(&["12-26".into(), "12-27".into()], &[("free".into(), vec![Some(5.0), Some(7.0)])], "", false) }), s("חשבונות <b>&", View::Table { columns: vec!["page".into(), "opened".into()], rows: vec![vec!["/a".into(), "3".into()]] }), s("Lines", View::Logs { lines: vec!["a < b & \"c\"".into()] }), s("Nothing", View::Empty { why: "no data".into() })];
        let p = picture("Test", "last 24 h", &v).unwrap(); assert_eq!(&p[1..4], b"PNG"); if let Ok(f) = std::env::var("ORBIT_PICTURE") { std::fs::write(f, p).unwrap() }
    }
}
