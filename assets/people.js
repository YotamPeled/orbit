'use strict';
const $ = i => document.getElementById(i), bad = t => { const b = $('bad'); b.textContent = t || ''; b.hidden = !t; };
const bytes = s => Uint8Array.from(atob(s.replace(/-/g, '+').replace(/_/g, '/')), c => c.charCodeAt(0));
const text = b => btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
const post = async (u, b) => { let r; try { r = await fetch(u, {method: 'POST', headers: {'content-type': 'application/json'}, body: JSON.stringify(b || {})}); } catch { throw Error('Orbit did not answer. Check your connection and try again.'); } const v = await r.json().catch(() => ({})); if (!r.ok) throw Error(v.error || 'Something went wrong. Try again.'); return v; };
const why = e => e.name === 'NotAllowedError' ? 'That was cancelled or took too long. Try again.' : e.name === 'InvalidStateError' ? 'This device has already joined. Use Sign in instead.' : e.message;
const busy = async (b, f) => { bad(); b.disabled = true; try { await f(); } catch (e) { bad(why(e)); b.disabled = false; } };
const able = () => { if (!window.PublicKeyCredential) throw Error('This browser cannot sign you in with a fingerprint, face or device code. Open the link in Chrome, Safari, Edge or Firefox.'); };

const join = $('join'); if (join) join.onclick = () => busy(join, async () => {
  able(); const s = await post(`/join/${join.dataset.token}/start`), o = s.options.publicKey; o.challenge = bytes(o.challenge); o.user.id = bytes(o.user.id); (o.excludeCredentials || []).forEach(c => c.id = bytes(c.id));
  const c = await navigator.credentials.create({publicKey: o}); await post('/join/finish', {ticket: s.ticket, credential: {id: c.id, rawId: text(c.rawId), type: c.type, extensions: {}, response: {attestationObject: text(c.response.attestationObject), clientDataJSON: text(c.response.clientDataJSON)}}}); location.replace(join.dataset.to);
});
const enter = $('enter'); if (enter) enter.onclick = () => busy(enter, async () => {
  able(); const s = await post('/enter/start'), o = s.options.publicKey; o.challenge = bytes(o.challenge); (o.allowCredentials || []).forEach(c => c.id = bytes(c.id));
  const c = await navigator.credentials.get({publicKey: o}), r = c.response; await post('/enter/finish', {ticket: s.ticket, credential: {id: c.id, rawId: text(c.rawId), type: c.type, extensions: {}, response: {authenticatorData: text(r.authenticatorData), clientDataJSON: text(r.clientDataJSON), signature: text(r.signature), userHandle: r.userHandle ? text(r.userHandle) : null}}}); location.replace(enter.dataset.to);
});
const copy = $('copy'); if (copy) copy.onclick = async () => { const l = $('link'); l.select(); try { await navigator.clipboard.writeText(l.value); } catch { document.execCommand('copy'); } copy.textContent = 'Copied'; };
const give = $('give'); if (give) give.onsubmit = ev => { ev.preventDefault(); const b = give.querySelector('button'), name = b.textContent; b.textContent = give.querySelector('input') ? 'Trying it out…' : 'Making it…'; busy(b, async () => {
  const v = await post(give.dataset.to, Object.fromEntries(new FormData(give))), a = $('after'), done = t => { give.hidden = true; a.hidden = false; a.className = 'good'; a.innerHTML = t; const f = a.querySelector('[download]'); if (f) f.click(); };
  if (v.done) return done(v.done);
  give.hidden = true; a.hidden = false; const l = document.createElement('a'); l.href = `https://t.me/${v.telegram}?start=orbit`; l.target = '_blank'; l.rel = 'noreferrer'; l.className = 'button big'; l.style.textAlign = 'center'; l.textContent = 'Open Telegram and press Start'; const p = document.createElement('p'); p.className = 'hint'; p.textContent = 'This page goes on by itself once you pressed Start.'; a.replaceChildren(l, p);
  const from = give.dataset.to.split('/').pop(); for (let i = 0; i < 200; i++) { await new Promise(r => setTimeout(r, 3000)); const t = await post(`/telegram/${from}`); if (t.done) return done(t.done); }
}).then(() => b.textContent = name); };
