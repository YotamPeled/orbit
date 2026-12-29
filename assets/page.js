// Draws what Orbit describes. Text is only ever set as text, so a log line or a page name cannot run here.
const main = document.getElementById("board"), period = document.getElementById("period"), charts = new Map();
const el = (tag, text, cls) => { const e = document.createElement(tag); if (text !== undefined) e.textContent = text; if (cls) e.className = cls; e.dir = "auto"; return e; };
async function draw() {
  const r = await fetch(`/d/${main.dataset.id}/data?period=${encodeURIComponent(period.value)}`).catch(() => null);
  if (r && r.status === 401) return location.assign(`/login?to=${main.dataset.id}`);
  let note = document.getElementById("stale");
  if (!r || !r.ok) { if (!note) { note = el("p", "These numbers are old: Orbit does not answer right now.", "bad"); note.id = "stale"; main.before(note); } return; }
  if (note) note.remove();
  const panels = await r.json(); for (const c of charts.values()) c.dispose(); charts.clear();
  main.replaceChildren(...panels.map(p => {
    const s = el("section", undefined, p.kind); const h = el("h3", p.title); if (p.note) h.append(el("small", p.note)); s.append(h);
    if (p.kind === "chart") s.append(el("div", undefined, "chart"));
    if (p.kind === "number") s.append(el("div", p.text, "big"));
    if (p.kind === "empty") s.append(el("div", p.why, "why"));
    if (p.kind === "logs") s.append(el("pre", p.lines.join("\n")));
    if (p.kind === "table") { const t = el("table"), row = (c, tag) => { const x = el("tr"); x.append(...c.map(v => el(tag, v))); return x; }; t.append(row(p.columns, "th"), ...p.rows.map(c => row(c, "td"))); s.append(t); }
    return s;
  }));
  panels.forEach((p, i) => { if (p.kind !== "chart") return; const c = echarts.init(main.children[i].querySelector(".chart"), null, { renderer: "svg" }); c.setOption(p.option); charts.set(i, c); });
}
period.addEventListener("change", draw); addEventListener("resize", () => charts.forEach(c => c.resize()));
draw(); setInterval(() => { if (!document.hidden) draw(); }, 30000);
