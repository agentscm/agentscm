const AGENT = { claude: ['Claude Code', 'claudecode', 'h-bloom'], codex: ['Codex', 'codex', 'h-lagoon'], cursor: ['Cursor', 'cursor', 'h-sky'], copilot: ['Copilot', 'copilot', 'h-ink'], gemini: ['Gemini', 'gemini', 'h-ink'], grok: ['Grok', 'grok', 'h-ink'] }
const TABS = [['now', 'Now', 'broadcast'], ['tamed', 'Tamed', 'shield-check'], ['activity', 'Activity', 'clock-history']]
// Low starting guesses, rounded down. Duplicate starts and catch-ups are counted, never timed.
const MINUTES = { headsup: 2, pickup: 5 }
const PAGE = 6
const MAX_PAGES = 6 // shortcut: the newest 300 tasks plus everything in progress; page Activity from the Hub when history goes deeper
let MARKS = {}, drawn = false, last = null, shown = PAGE, filter = 'all', who = '', file = '', counted = false, lastAt = 0, tshown = 12, nshown = 8
const $ = (id) => document.getElementById(id)
const name = (a) => AGENT[a]?.[0] ?? a ?? 'An agent'
const hue = (a) => AGENT[a]?.[2] ?? 'h-ink'
const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]))
const num = (n) => Number(n ?? 0).toLocaleString('en-US')
const words = (n) => (n < 10 ? ['No', 'One', 'Two', 'Three', 'Four', 'Five', 'Six', 'Seven', 'Eight', 'Nine'][n] : String(n))
// The link carries the token in its fragment. It moves to this tab's session storage and leaves the address bar.
const KEY = 'agentscm-local-token'
const fromLink = /^#token=([^&]+)/.exec(location.hash)
if (fromLink) { try { sessionStorage.setItem(KEY, decodeURIComponent(fromLink[1])) } catch { sessionStorage.removeItem(KEY) } history.replaceState(null, '', location.pathname + location.search) }
const token = sessionStorage.getItem(KEY)
const get = async (p) => { if (!token) throw new Error(`${p} answered 401`); const r = await fetch(p, { headers: { authorization: `Bearer ${token}` } }); if (!r.ok) throw new Error(`${p} answered ${r.status}`); return r.json() }
const clock = (t) => new Date(t * 1000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })
const day = (t) => new Date(t * 1000).toLocaleDateString([], { month: 'short', day: 'numeric' })
const when = (t) => (new Date(t * 1000).toDateString() === new Date().toDateString() ? clock(t) : `${day(t)}, ${clock(t)}`)
const span = (s) => (s < 60 ? 'under a minute' : s < 3600 ? `${Math.floor(s / 60)} min` : s < 86400 ? `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min` : `${Math.floor(s / 86400)} days`)
const base = (f) => f.split('/').pop()
const other = (a, b) => (a === b ? `another ${name(a)} session` : name(a)) // two sessions of one agent
const chip = (f, shared, attrs = '') => `<li class="file${shared ? ' shared' : ''}" title="${esc(f)}"${attrs}>${esc(base(f))}</li>`
const mark = (a) => `<span class="mark ${hue(a)}" aria-hidden="true">${MARKS[AGENT[a]?.[1]] ? `<svg viewBox="0 0 24 24" fill="currentColor" fill-rule="evenodd"><path d="${MARKS[AGENT[a][1]]}" clip-rule="evenodd"/></svg>` : '<i class="bi bi-robot"></i>'}</span>`
const tile = (icon, h) => `<span class="mark ${h}" aria-hidden="true"><i class="bi bi-${icon}"></i></span>`
const total = (u) => (u?.observations ? (u.input_tokens ?? 0) + (u.output_tokens ?? 0) : 0)
const put = (id, html) => { if ($(id).dataset.html !== html) { $(id).innerHTML = html; $(id).dataset.html = html } } // open details survive a refresh
const BOILERPLATE = /^Session ended without a reported final work outcome\.?$/

async function load() {
  const since = Math.floor(Date.now() / 1000) - 90 * 86400 + 3600 // the Hub refuses a window over 90 days; an hour of slack covers clock drift
  const missed = [] // 3: a measurement read that failed is said, never shown as zero
  const soft = (p, empty, what) => get(p).catch(() => { missed.push(what); return empty })
  const [first, overview, insights, metrics] = await Promise.all([
    get('/v1/hub/standup/work?limit=50'), get('/v1/hub/standup/overview'),
    soft(`/v1/hub/standup/insights?since=${since}`, {}, 'time and rework figures'), soft(`/v1/hub/standup/value-metrics?since=${since}&limit=50`, {}, 'the counts of times AgentSCM stepped in'),
  ])
  const list = { items: [...(first.items ?? [])] }
  let cursor = first.next_cursor
  for (let page = 1; cursor && page < MAX_PAGES; page++) { const more = await get(`/v1/hub/standup/work?limit=50&cursor=${encodeURIComponent(cursor)}`); list.items.push(...(more.items ?? [])); cursor = more.next_cursor }
  const cut = Boolean(cursor)
  const listed = new Set(list.items.map((w) => w.id))
  list.items.push(...(overview.current ?? []).filter((w) => !listed.has(w.id))) // in progress, but older than the pages read
  // The list route is a light index; full records come with the overview, or one read for an older picked-up task.
  const full = Object.fromEntries((overview.recent ?? []).map((r) => r.item).concat(overview.current ?? []).map((w) => [w.id, w]))
  const insight = Object.fromEntries((insights.items ?? []).map((i) => [i.work_id, i]))
  for (const w of (list.items ?? []).filter((w) => !full[w.id] && insight[w.id]?.signals?.takeovers > 0)) full[w.id] = await get(`/v1/hub/standup/work/${w.id}`)
  const works = (list.items ?? []).map((w) => ({ ...w, ...(full[w.id] ?? {}) }))
  const usage = Object.fromEntries(await Promise.all(works.slice(0, 60).map(async (w) => [w.id, (await get(`/v1/hub/standup/work/${w.id}/usage`).catch(() => { missed.includes('token reports') || missed.push('token reports'); return { items: [] } })).items ?? []])))
  const picked = []
  for (const w of works.filter((w) => insight[w.id]?.signals?.takeovers > 0)) {
    const before = (usage[w.id] ?? []).filter((u) => u.generation < w.generation)
    picked.push({ w, from: (w.participants ?? []).find((p) => p.session !== w.lead_session)?.agent,
      input: before.reduce((s, u) => s + (u.input_tokens ?? 0), 0), output: before.reduce((s, u) => s + (u.output_tokens ?? 0), 0) })
  }
  const repo = works[0]?.repository ?? metrics.scope?.[0]?.repository
  // The shared-file notices feed is addressed to an agent's own token and refuses this read-only one, so the
  // heads-up rows come from the overlaps of the tasks themselves and their count from the value metrics.
  const notices = []
  const gone = (await Promise.all(works.filter((w) => w.state === 'finished').slice(0, 60).map((w) => get(`/v1/hub/standup/work/${w.id}/operational`).then((o) => o.outcome?.value === 'abandoned' && w.id, () => null)))).filter(Boolean)
  const requests = (await soft('/v1/hub/standup/coordination?limit=100', { requests: [] }, 'requests between agents')).requests ?? []
  return { works, overview, insight, metrics, picked, notices, repo, usage, requests, gone, missed, cut }
}

function render(d) {
  const { works, overview, insight, metrics, picked, notices, repo, usage, requests, gone, missed, cut } = d
  const gap = missed.length ? `<p class="err" role="status">The Hub did not answer for ${esc(missed.join(', '))} just now, so those parts may read low. The page tries again by itself.</p>` : ''
  const byId = Object.fromEntries(works.map((w) => [w.id, w]))
  const active = works.filter((w) => w.state !== 'finished' && w.state !== 'abandoned')
  const finished = works.filter((w) => w.state === 'finished')
  const dup = metrics.issues?.duplicate_starts?.observed ?? 0
  const overlaps = (overview.overlaps ?? []).map((o) => { const [early, late] = o.left.created_seq > o.right.created_seq ? [o.right, o.left] : [o.left, o.right]
    return { early, late, files: (o.reasons ?? []).map((r) => r.left_path) } })
  d.overlaps = overlaps
  $('where').textContent = repo ? `on this computer · ${repo}` : 'on this computer'
  const now = Date.now() / 1000

  const moving = active.filter((w) => w.state === 'active'), blocked = active.filter((w) => w.state === 'blocked'), paused = active.filter((w) => w.state === 'paused')
  const sharing = new Set(overlaps.flatMap((o) => [o.early.id, o.late.id])).size, sharedFiles = new Set(overlaps.flatMap((o) => o.files)).size
  const aside = [blocked.length && `${words(blocked.length)} blocked`, paused.length && `${words(paused.length)} paused`].filter(Boolean).join(', ').toLowerCase()
  $('h1').innerHTML = active.length
    ? `${words(moving.length)} ${moving.length === 1 ? 'task is' : 'tasks are'} moving.<em>${aside ? ` ${aside[0].toUpperCase()}${aside.slice(1)}.` : ''}${sharing ? ` ${words(sharing)} agents share ${sharedFiles === 1 ? 'a file' : `${sharedFiles} files`}, and each was told.` : ''}</em>`
    : works.length ? 'No agent is at work right now.' : 'No agent has reported here yet.'
  const rank = { active: 0, blocked: 1, paused: 2 }
  const stateWords = (w) => w.state === 'blocked' ? `blocked since ${esc(when(w.blocker?.at ?? w.updated_at))}`
    : w.state === 'paused' ? `paused since ${esc(when(w.current?.at ?? w.updated_at))}`
    : `working${insight[w.id]?.timing?.active_seconds >= 60 ? `, ${span(insight[w.id].timing.active_seconds)} active` : ''}, ${w.claim_status === 'stale' ? 'quiet since' : 'last check-in'} ${esc(when(w.last_checkin_at ?? w.updated_at))}`

  const o0 = [...overlaps].sort((x, y) => y.late.updated_at - x.late.updated_at)[0]
  put('hero', o0 ? `<a class="hero" href="#tamed" aria-label="The latest catch: see the record">
    <p class="lede"><b>Latest catch</b>${esc(when(o0.late.updated_at))}</p>
    <ol class="beats">
      <li style="--i:0" class="${hue(o0.early.lead_agent)}">${mark(o0.early.lead_agent)}<b>${esc(name(o0.early.lead_agent))}</b><span class="say">was already changing <code>${esc(base(o0.files[0] ?? 'a file'))}</code></span></li>
      <li style="--i:1" class="${hue(o0.late.lead_agent)}">${mark(o0.late.lead_agent)}<b>${esc(name(o0.late.lead_agent))}</b><span class="say">reached for the same file</span></li>
      <li style="--i:2">${tile('shield-check', 'h-warn')}<b>AgentSCM</b><span class="say">told ${esc(name(o0.late.lead_agent))} first, with ${esc(name(o0.early.lead_agent))}’s task and latest note</span></li>
    </ol>
    <p class="go">See the record<i class="bi bi-arrow-right" aria-hidden="true"></i></p></a>` : '')

  // ---- Now ----
  const partner = (w, f) => overlaps.filter((o) => o.files.includes(f) && (o.early.id === w.id || o.late.id === w.id)).map((o) => (o.early.id === w.id ? o.late : o.early))
  // a task that shares a file is never held back by the cap: the joining line needs every side on screen
  const lanes = [...active].sort((x, y) => (rank[x.state] ?? 0) - (rank[y.state] ?? 0)).filter((w, i) => i < nshown || overlaps.some((o) => o.early.id === w.id || o.late.id === w.id))
  put('p-now', active.length ? `<div class="floor" id="floor"><ol>${lanes.map((w) => {
    const note = w.current && !w.blocker && !BOILERPLATE.test(w.current.summary ?? '') ? w.current.summary : ''
    const told = [...new Set((w.scope ?? []).flatMap((f) => partner(w, f)).map((o) => name(o.lead_agent)))]
    const files = [...(w.scope ?? [])].sort((x, y) => partner(w, x).length - partner(w, y).length)
    const few = files.length > 8 ? [...files.filter((f) => !partner(w, f).length).slice(0, 6), ...files.filter((f) => partner(w, f).length)] : files
    return `<li class="lane row ${hue(w.lead_agent)} is-${esc(w.state)}">${mark(w.lead_agent)}<div>
      <p class="agent">${esc(name(w.lead_agent))} <span>· ${stateWords(w)}</span></p><h3>${esc(w.title)}</h3>
      ${note ? `<p class="note clamp">${esc(note)}</p>` : ''}${w.blocker ? `<p class="stuck"><i class="bi bi-exclamation-octagon" aria-hidden="true"></i><span class="clamp">${esc(w.blocker.summary ?? 'Blocked')}</span></p>` : ''}${w.next_action ? `<p class="next"><b>Next</b>${esc(w.next_action)}</p>` : ''}
      <ul class="files" aria-label="Files">${few.filter((f) => !partner(w, f).length).map((f) => chip(f, partner(w, f).length, ` data-work="${esc(w.id)}" data-file="${esc(f)}"`)).join('')}${files.length > few.length ? `<li class="file rest">and ${files.length - few.length} more, in Activity</li>` : ''}${few.filter((f) => partner(w, f).length).map((f) => chip(f, partner(w, f).length, ` data-work="${esc(w.id)}" data-file="${esc(f)}"`)).join('<li class="brk" role="presentation"></li>')}</ul>
      ${told.length ? `<p class="said">Possible collision with ${esc(told.join(' and '))}. Each agent was told.</p>` : ''}
      ${total(insight[w.id]?.usage) ? `<p class="small">${num(total(insight[w.id].usage))} tokens reported</p>` : ''}</div></li>`
  }).join('')}</ol>${active.length > lanes.length ? `<button type="button" class="more" id="more-now">Show ${Math.min(8, active.length - lanes.length)} more</button>` : ''}</div>` : `<p class="quiet">Nothing is in progress. A task shows here as soon as one of your agents starts it.</p>`)
  join(overlaps)

  // ---- Tamed: each time AgentSCM stepped in, and what your agents' own reports measure ----
  const told = metrics.issues?.contested_edits?.notices ?? {}, acts = []
  for (const n of notices) { const to = byId[n.intent], from = n.notice ?? {}
    acts.push({ at: n.at, seq: n.seq, kind: 'headsup', icon: 'signpost-split', h: 'h-warn',
      what: `Told ${esc(name(to?.lead_agent))} that ${esc(other(from.agent, to?.lead_agent))} started on a file it is changing`,
      proof: `${esc(name(from.agent))} is working on “${esc(from.task)}”${to ? `; ${esc(name(to.lead_agent))} on “${esc(to.title)}”` : ''}.`, files: from.your_paths ?? [] }) }
  for (const o of overlaps) acts.push({ at: o.late.updated_at, seq: o.late.updated_seq, kind: 'headsup', icon: 'signpost-split', h: 'h-warn',
    what: `Told ${esc(name(o.late.lead_agent))}, before its edit, that ${esc(other(o.early.lead_agent, o.late.lead_agent))} had the file first`,
    proof: `It was given ${esc(name(o.early.lead_agent))}’s task and latest note${o.early.current?.summary && !BOILERPLATE.test(o.early.current.summary) ? `: <q>${esc(o.early.current.summary)}</q>` : '.'}`, files: o.files })
  for (const p of picked) acts.push({ at: p.w.updated_at, seq: p.w.updated_seq, kind: 'pickup', icon: 'arrow-return-right', h: 'h-brand',
    what: `Carried “${esc(p.w.title)}” over to ${esc(name(p.w.lead_agent))}${p.from ? ` after ${esc(name(p.from))} stopped` : ''}`,
    proof: `${p.w.next_action ? `Next step on record: <q>${esc(p.w.next_action)}</q>. ` : ''}Carried with it: the task description${p.w.current?.summary ? ', the latest note' : ''} and ${(p.w.scope ?? []).length} declared ${(p.w.scope ?? []).length === 1 ? 'file' : 'files'}.`, files: p.w.scope ?? [] })
  for (const r of requests) acts.push({ at: r.created_at, seq: r.created_seq ?? 0, kind: 'request', icon: 'chat-left-dots', h: 'h-sky',
    what: `${esc(name(r.requester?.agent))} asked ${esc((r.targets ?? []).map((t) => name(byId[t.work_id]?.lead_agent)).join(' and ') || 'another agent')} to agree who changes what`,
    proof: `${r.status === 'resolved' ? 'Settled between the agents.' : r.status === 'withdrawn' ? 'Withdrawn.' : 'Still open.'}${r.responses?.at(-1)?.note ? ` Latest reply: <q>${esc(r.responses.at(-1).note)}</q>` : ''}`, files: [] })
  const ctx = {}
  for (const e of (metrics.evidence ?? []).filter((e) => e.kind === 'context')) (ctx[e.observed_at] ??= []).push(e)
  for (const [at, es] of Object.entries(ctx)) acts.push({ at: Number(at), seq: 0, kind: 'catchup', icon: 'journal-arrow-down', h: 'h-ink',
    what: `Brought a session up to date with ${es.length} ${es.length === 1 ? 'update' : 'updates'} from other tasks`,
    proof: `About ${[...new Set(es.map((e) => byId[e.work_id]?.title).filter(Boolean))].map((t) => `“${esc(t)}”`).join(', ') || 'other work in this repository'}.`, files: [] })
  acts.sort((x, y) => y.at - x.at || y.seq - x.seq)
  const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`
  // The Hub can count fewer heads-ups than the shared files listed below; the figure never reads lower than its own rows.
  const heads = Math.max(told.observed ?? 0, overlaps.length) + notices.length, picks = picked.length, catchups = Object.keys(ctx).length
  const stepped = heads + picks + catchups + requests.length + dup, mins = heads * MINUTES.headsup + picks * MINUTES.pickup
  const first = works.length ? Math.min(...works.map((w) => w.created_at)) : null

  // what the agents' token reports say about rework
  const reports = Object.values(usage).flat(), tok = (u) => (u.input_tokens ?? 0) + (u.output_tokens ?? 0), allTok = reports.reduce((n, u) => n + tok(u), 0)
  const phases = [['implementation', 'Building', 'var(--brand)'], ['review', 'Review', 'var(--sky)'], ['test', 'Testing', 'var(--lagoon)'], ['repair', 'Repair', 'var(--warn-fill)'], ['other', 'Other', 'var(--rule-strong)']]
    .map(([k, l, c]) => [l, reports.filter((u) => u.phase === k).reduce((n, u) => n + tok(u), 0), c])
  const failed = reports.filter((u) => u.outcome === 'failed'), repairTok = phases[3][1]
  const sig = (k) => Object.values(insight).reduce((n, i) => n + (i.signals?.[k] ?? 0), 0)
  const time = (k) => Object.values(insight).reduce((n, i) => n + (i.timing?.[k] ?? 0), 0)
  const outcomes = [['Went ahead knowing', told.proceeded, 'var(--ok-fill)'], ['Moved to other work', told.went_elsewhere, 'var(--brand)'], ['Asked for the file', told.asked, 'var(--sky)'], ['Was handed the file', told.handed_off, 'var(--lagoon)'], ['Pushed through', told.pushed_through, 'var(--warn-fill)'], ['Not settled yet', (told.pending ?? 0) + (told.unknown ?? 0), 'var(--rule-strong)']]
  const times = [['Active', time('active_seconds'), 'var(--ok-fill)'], ['Paused', time('paused_seconds'), 'var(--brand)'], ['Blocked', time('blocked_seconds'), 'var(--warn-fill)'], ['Handing over', time('handover_seconds'), 'var(--sky)'], ['Between check-ins', time('unknown_seconds'), 'var(--rule-strong)']]

  put('p-tamed', works.length ? `
    <ul class="figures">
      <li><p class="n">${stepped}</p><h3>${stepped === 1 ? 'time AgentSCM stepped in' : 'times AgentSCM stepped in'}</h3><p>${[heads && plural(heads, 'heads-up') + ' on a shared file', picks && plural(picks, 'task') + ' carried over', catchups && plural(catchups, 'catch-up'), requests.length && plural(requests.length, 'request') + ' between agents', plural(dup, 'duplicate start') + ' caught'].filter(Boolean).join(' · ')}</p></li>
      <li><p class="n">${mins}<small>min</small></p><h3>saved, at a low guess</h3><p>${plural(heads, 'heads-up')} × ${MINUTES.headsup} min + ${plural(picks, 'pickup')} × ${MINUTES.pickup} min. Everything else is counted, not timed.</p></li>
    </ul>

    <h2>Rework, measured</h2>
    <p class="small since">${reports.length ? `From the ${plural(reports.length, 'token report')} your agents sent, ${num(allTok)} tokens in all. Repair is work on something already written.` : 'No agent has sent a token report yet. Rework shows here once they do.'}</p>
    <ul class="stats wide">
      <li><b>${allTok ? Math.round((repairTok / allTok) * 100) : 0}%</b><span>of reported tokens went to repair${repairTok ? ` (${num(repairTok)})` : ''}</span></li>
      <li><b>${failed.length}</b><span>${failed.length === 1 ? 'attempt' : 'attempts'} reported as failed${failed.length ? ` (${num(failed.reduce((n, u) => n + tok(u), 0))} tokens)` : ''}</span></li>
      <li><b>${sig('reopened')}</b><span>${sig('reopened') === 1 ? 'task' : 'tasks'} reopened after finishing</span></li>
      <li><b>${sig('takeovers') + sig('handovers')}</b><span>${sig('takeovers') + sig('handovers') === 1 ? 'task' : 'tasks'} picked up or handed over, not restarted</span></li>
    </ul>
    ${meter(phases, num, 'tokens')}

    ${told.observed ? `<h2>What agents did once told</h2>
    <p class="small since">${plural(told.observed, 'heads-up')} before an edit to a file another agent held.</p>${meter(outcomes, String, '')}` : ''}

    <h2>Where the time went</h2>
    <p class="small since">Across ${plural(works.length, 'task')}. “Between check-ins” is time the Hub has no report for.</p>${meter(times, span, '')}

    ${gap}<h2>Every time it stepped in</h2>${first ? `<p class="small since">Since ${day(first)}. This page looks back 90 days at most.</p>` : ''}
    ${acts.length ? `<ol class="acts">${acts.slice(0, shown).map((a) => `<li class="row">${tile(a.icon, a.h)}<div><p class="what">${a.what}</p><p class="proof clamp">${a.proof}</p>${a.files.length ? `<ul class="files">${a.files.map((f) => chip(f, a.kind === 'headsup')).join('')}</ul>` : ''}</div>
      <p class="side small">${MINUTES[a.kind] ? `<b>${MINUTES[a.kind]} min</b>` : ''}<time datetime="${new Date(a.at * 1000).toISOString()}">${when(a.at)}</time></p></li>`).join('')}</ol>
    ${acts.length > shown ? `<button type="button" class="more" id="older">Show ${Math.min(PAGE, acts.length - shown)} older</button>` : ''}` : `<p class="quiet">AgentSCM has not had to step in yet. When two agents reach for the same file, or a new session picks up a paused task, it shows here with what was recorded.</p>`}`
    : `<p class="quiet">Nothing recorded yet. This fills in as your agents work.</p>`)

  // ---- Activity: tasks, newest first, each with its moments and stored detail ----
  const ev = {}
  const add = (id, at, seq, html) => (ev[id] ??= []).push({ at, seq, html })
  for (const w of works) {
    const pick = picked.find((p) => p.w.id === w.id)
    add(w.id, w.created_at, w.created_seq ?? 0, `${esc(name(pick?.from ?? w.lead_agent))} started it.`)
    if (pick) add(w.id, w.updated_at, w.updated_seq, `${esc(name(w.lead_agent))} picked it up${pick.from ? ` where ${esc(name(pick.from))} left it` : ''}.`)
    else if (w.current && w.state !== 'finished' && !BOILERPLATE.test(w.current.summary ?? '') && w.current.kind !== 'start')
      add(w.id, w.current.at, w.updated_seq, `${w.current.kind === 'decision' ? 'Decision' : w.current.kind === 'blocker' ? 'Blocked' : w.current.kind === 'pause' ? 'Paused' : 'Check-in'}: <q>${esc(w.current.summary)}</q>`)
  }
  const dropped = new Set(gone) // shortcut: outcomes are read for the 60 newest ended tasks; page the read when history goes deeper
  const ended = Object.fromEntries((overview.recent ?? []).filter((r) => r.ended?.reason).map((r) => [r.item.id, r.ended.reason]))
  for (const w of finished) { const said = ended[w.id] ?? (BOILERPLATE.test(w.current?.summary ?? '') ? '' : w.current?.summary)
    add(w.id, w.updated_at, w.updated_seq, `${dropped.has(w.id) ? '<span class="dropped">Dropped.</span>' : '<span class="done">Finished.</span>'}${said ? ` <q>${esc(said)}</q>` : ''}`) }
  for (const o of overlaps) add(o.late.id, o.late.updated_at, o.late.updated_seq + 0.5, `Told that ${esc(other(o.early.lead_agent, o.late.lead_agent))} is in the same file, before editing it.`)
  const agentsOf = (w) => [...new Set([w.lead_agent, ...(w.participants ?? []).map((p) => p.agent)].filter(Boolean))]
  const pool = (filter === 'open' ? active : filter === 'done' ? finished : works).filter((w) => (!who || agentsOf(w).includes(who)) && (!file || (w.scope ?? []).includes(file)))
  const sorted = [...pool].sort((x, y) => (y.updated_at ?? 0) - (x.updated_at ?? 0) || (y.updated_seq ?? 0) - (x.updated_seq ?? 0))
  put('p-activity', works.length ? `
    <div class="seg" role="group" aria-label="Show">${[['all', 'All tasks', works.length], ['open', 'In progress', active.length], ['done', 'Finished', finished.length]].map(([k, l, n]) => `<button type="button" data-filter="${k}" aria-pressed="${filter === k}">${l}<b>${n}</b></button>`).join('')}<span class="pick"><select id="f-who" aria-label="Agent" class="${who ? 'on' : ''}"><option value="">Any agent</option>${[...new Set(works.flatMap(agentsOf))].map((a) => `<option value="${esc(a)}"${a === who ? ' selected' : ''}>${esc(name(a))}</option>`).join('')}</select><select id="f-file" aria-label="File" class="${file ? 'on' : ''}"><option value="">Any file</option>${[...new Set(works.flatMap((w) => w.scope ?? []))].sort().map((f) => `<option value="${esc(f)}"${f === file ? ' selected' : ''}>${esc(f)}</option>`).join('')}</select></span></div>
    ${cut ? `<p class="small">Showing the ${MAX_PAGES * 50} newest tasks and everything in progress. Older finished tasks are in the Hub but not listed here.</p>` : ''}${sorted.length ? `<ul class="tasks">${sorted.slice(0, tshown).map((w) => `<li class="row ${hue(w.lead_agent)}">${mark(w.lead_agent)}<div>
      <p class="agent">${esc(name(w.lead_agent))} <span>· ${dropped.has(w.id) ? `<span class="dropped">dropped ${esc(when(w.updated_at))}</span>` : w.state === 'finished' ? `<span class="done">finished ${esc(when(w.updated_at))}</span>` : w.state === 'blocked' ? 'blocked' : w.state === 'paused' ? 'paused' : 'in progress'}</span></p><h3>${esc(w.title)}</h3>
      <ol class="moments">${(ev[w.id] ?? []).sort((x, y) => x.at - y.at || x.seq - y.seq).map((e) => `<li><time datetime="${new Date(e.at * 1000).toISOString()}">${when(e.at)}</time><span>${e.html}</span></li>`).join('')}</ol>
      <details data-task="${esc(w.id)}"><summary><i class="bi bi-chevron-right" aria-hidden="true"></i>Task detail</summary><div class="detail"><p class="small">Reading this task from the Hub…</p></div></details></div></li>`).join('')}</ul>${sorted.length > tshown ? `<button type="button" class="more" id="more-tasks">Show ${Math.min(12, sorted.length - tshown)} more</button>` : ''}` : `<p class="quiet">No task matches. Try another agent or file.</p>`}`
    : `<p class="quiet">No activity yet. It shows here once an agent starts a task.</p>`)

  const counts = { now: active.length, tamed: stepped, activity: works.length }
  for (const [id] of TABS) $(`t-${id}`).querySelector('b').textContent = counts[id]
}

// What the engine stores for one task, read when its detail is opened.
async function detail(el) {
  const id = el.dataset.task, w = last.works.find((x) => x.id === id), t = last.insight[id]?.timing ?? {}
  const [intent, usage, op] = await Promise.all([get(`/v1/hub/standup/work/${id}/intent`), get(`/v1/hub/standup/work/${id}/usage`).catch(() => ({ items: [] })), get(`/v1/hub/standup/work/${id}/operational`).catch(() => ({}))])
  const people = w.participants?.length ? w.participants : [{ agent: w.lead_agent, session: w.lead_session }]
  const reports = usage.items ?? [], tokens = reports.reduce((n, u) => n + (u.input_tokens ?? 0) + (u.output_tokens ?? 0), 0)
  const parts = [['Active', t.active_seconds, 'var(--ok-fill)'], ['Paused', t.paused_seconds, 'var(--brand)'], ['Blocked', t.blocked_seconds, 'var(--warn-fill)'], ['Handing over', t.handover_seconds, 'var(--sky)'], ['Between check-ins', t.unknown_seconds, 'var(--rule-strong)']].filter((p) => p[1] > 0)
  const others = (f) => (last.overlaps ?? []).filter((o) => o.files.includes(f) && (o.early.id === id || o.late.id === id)).map((o) => (o.early.id === id ? o.late : o.early))
  const pickups = last.insight[id]?.signals?.takeovers ?? 0, decisions = intent.decisions ?? [], scope = intent.scope ?? w.scope ?? []
  const sec = (title, body) => `<section class="sec"><h4>${title}</h4>${body}</section>`
  el.querySelector('.detail').innerHTML = `
    <p class="about">${esc(intent.description || w.description || 'No description was recorded for this task.')}</p>
    <ul class="stats">
      <li><b>${t.active_seconds ? span(t.active_seconds) : '–'}</b><span>${t.active_seconds ? 'active time recorded' : 'no active time on record'}</span></li>
      <li><b>${num(tokens)}</b><span>tokens reported</span></li>
      <li><b>${people.length}</b><span>${people.length === 1 ? 'session worked on it' : 'sessions worked on it'}</span></li>
      <li><b>${decisions.length}</b><span>${decisions.length === 1 ? 'decision on record' : 'decisions on record'}</span></li>
    </ul>
    ${parts.length ? sec('Where the time went', `<div class="bar" role="img" aria-label="${parts.map((p) => `${p[0]} ${span(p[1])}`).join(', ')}">${parts.map((p) => `<i style="flex:${p[1]};background:${p[2]}"></i>`).join('')}</div>
      <ul class="legend">${parts.map((p) => `<li><i style="background:${p[2]}"></i>${p[0]} <span class="small">${span(p[1])}</span></li>`).join('')}</ul>`) : ''}
    ${sec('Who worked on it', `<ul class="who">${people.map((p) => `<li class="${hue(p.agent)}">${mark(p.agent)}<span><b>${esc(name(p.agent))}</b>${p.session === w.lead_session ? (w.state === 'finished' ? ' finished it' : ' has it now') : ' started it, then stopped'}${p.session ? ` <span class="small">session ${esc(p.session)}</span>` : ''}</span></li>`).join('')}</ul>${pickups ? `<p class="small">Picked up ${pickups === 1 ? 'once' : `${pickups} times`} by a new session, with the notes below.</p>` : ''}`)}
    ${w.state === 'finished' && w.current?.summary && !BOILERPLATE.test(w.current.summary) ? sec('How it ended', `<p>${esc(w.current.summary)}</p>`) : ''}
    ${intent.next_action && w.state !== 'finished' ? sec('Next step', `<p>${esc(intent.next_action)}</p>`) : ''}
    ${intent.blocker ? sec('Blocked on', `<p>${esc(intent.blocker.summary ?? intent.blocker)}</p>`) : ''}
    ${decisions.length ? sec('Decisions', `<ul class="notes">${decisions.map((x) => `<li>${esc(x.summary)} <span class="small">${esc(when(x.at))}</span></li>`).join('')}</ul>`) : ''}
    ${scope.length ? sec(`Files${op.reservation?.status === 'held' ? `, held by ${esc(name(op.reservation.holder_agent))}` : ''}`, `<ul class="notes">${scope.map((f) => `<li><span class="file${others(f).length ? ' shared' : ''}">${esc(f)}</span>${others(f).map((o) => ` <span class="small">also in “${esc(o.title)}” (${esc(name(o.lead_agent))})</span>`).join('')}</li>`).join('')}</ul>`) : ''}
    ${reports.length ? sec('Token reports', `<div class="scroll"><table><thead><tr><th>When</th><th>Agent</th><th>Model</th><th>Phase</th><th>Result</th><th class="n">In</th><th class="n">Out</th></tr></thead><tbody>${reports.map((u) => `<tr><td>${esc(when(u.received_at))}</td><td>${esc(name(u.agent))}</td><td>${esc(u.model && u.model !== 'unknown' ? u.model : 'Not reported')}</td><td>${esc(u.phase ?? '')}</td><td>${esc(u.outcome ?? '')}</td><td class="n">${num(u.input_tokens)}</td><td class="n">${num(u.output_tokens)}</td></tr>`).join('')}</tbody></table></div>`) : ''}
    ${sec('Where it lands', `<ul class="notes"><li>Branch ${intent.branch ? `<span class="file">${esc(intent.branch)}</span>` : '<span class="small">not recorded</span>'}</li><li>Pull request <span class="small">${intent.pr_link ? `linked${intent.pr_link.number ? `, number ${esc(intent.pr_link.number)}` : ''}` : 'none linked. Links appear once this Hub is connected to GitHub or GitLab'}</span></li><li>Merge <span class="small">${op.merge?.status && op.merge.status !== 'unknown' ? esc(op.merge.status) : 'not seen yet'}</span></li><li>Started <span class="small">${esc(when(w.created_at))}</span></li></ul>`)}`
}

// A segmented bar with its legend; zero parts are left out.
function meter(parts, fmt, unit) {
  const live = parts.filter((p) => p[1] > 0)
  if (!live.length) return ''
  return `<div class="bar" role="img" aria-label="${live.map((p) => `${p[0]} ${fmt(p[1])} ${unit}`).join(', ')}">${live.map((p) => `<i style="flex:${p[1]};background:${p[2]}"></i>`).join('')}</div>
    <ul class="legend">${live.map((p) => `<li><i style="background:${p[2]}"></i>${p[0]} <span class="small">${fmt(p[1])}${unit ? ` ${unit}` : ''}</span></li>`).join('')}</ul>`
}

// The line through every agent in one file: measured from the file chips, drawn in the right-hand gutter.
function join(overlaps) {
  const floor = $('floor'); if (!floor) return
  floor.querySelectorAll('.join, .joinlabel').forEach((n) => n.remove())
  if ($('p-now').hidden || !overlaps.length || innerWidth <= 820) return
  const box = floor.getBoundingClientRect()
  let paths = '', labels = '', lastY = -1e9
  ;[...new Set(overlaps.flatMap((o) => o.files))].forEach((f, i) => {
    const chips = [...floor.querySelectorAll('.file.shared')].filter((c) => c.dataset.file === f).map((c) => c.getBoundingClientRect()).sort((a, b) => a.top - b.top)
    if (chips.length < 2) return
    const x = box.width - 6 - i * 16, r = 14, ys = chips.map((c) => c.top + c.height / 2 - box.top), xs = chips.map((c) => c.right - box.left + 8), end = chips.length - 1
    paths += `<path pathLength="1" d="M${xs[0]} ${ys[0]} H${x - r} Q${x} ${ys[0]} ${x} ${ys[0] + r} V${ys[end] - r} Q${x} ${ys[end]} ${x - r} ${ys[end]} H${xs[end]}"/>`
    for (let k = 1; k < end; k++) paths += `<path pathLength="1" d="M${xs[k]} ${ys[k]} H${x}"/>`
    const first = overlaps.filter((o) => o.files.includes(f)).map((o) => o.early).sort((a, b) => (a.created_seq ?? 0) - (b.created_seq ?? 0))[0]
    labels += `<p class="joinlabel" style="top:${(lastY = Math.max((ys[0] + ys[1]) / 2, lastY + 110))}px"><strong>${chips.length} agents in ${esc(base(f))}</strong>${esc(name(first.lead_agent))} had it first. Each one after was told before editing.</p>`
  })
  floor.insertAdjacentHTML('beforeend', `<svg class="join${drawn ? '' : ' draw'}" aria-hidden="true">${paths}</svg>${labels}`)
  drawn = true
}

function show(id, focus) {
  if (!TABS.some(([t]) => t === id)) id = 'now'
  for (const [t] of TABS) { const on = t === id; $(`t-${t}`).setAttribute('aria-selected', on); $(`t-${t}`).tabIndex = on ? 0 : -1; $(`p-${t}`).hidden = !on }
  if (focus) $(`t-${id}`).focus()
  history.replaceState(null, '', `#${id}`)
  if (id === 'now' && last?.overlaps) join(last.overlaps)
  if (id === 'tamed' && last && !counted && !matchMedia('(prefers-reduced-motion: reduce)').matches) { counted = true
    for (const n of document.querySelectorAll('.figures .n')) { const t = n.firstChild, to = Number(t.nodeValue), t0 = performance.now()
      const step = (now) => { const k = Math.min(1, (now - t0) / 900); t.nodeValue = Math.round(to * (1 - (1 - k) ** 3)); if (k < 1) requestAnimationFrame(step) }; requestAnimationFrame(step)
      setTimeout(() => { t.nodeValue = to }, 1000) } } // a hidden tab pauses the frames; the figure must still end on its real value
}
$('tabs').innerHTML = TABS.map(([id, label, icon]) => `<button type="button" role="tab" id="t-${id}" aria-controls="p-${id}"><i class="bi bi-${icon}" aria-hidden="true"></i>${label}<b>0</b></button>`).join('')
$('tabs').addEventListener('click', (e) => { const b = e.target.closest('[role=tab]'); if (b) show(b.id.slice(2)) })
$('tabs').addEventListener('keydown', (e) => {
  const i = TABS.findIndex(([t]) => $(`t-${t}`).getAttribute('aria-selected') === 'true')
  const to = { ArrowRight: (i + 1) % TABS.length, ArrowLeft: (i + TABS.length - 1) % TABS.length, Home: 0, End: TABS.length - 1 }[e.key]
  if (to !== undefined) { e.preventDefault(); show(TABS[to][0], true) }
})
document.addEventListener('click', (e) => {
  if (e.target.id === 'older') { shown += PAGE; render(last) }
  if (e.target.id === 'more-tasks') { tshown += 12; render(last) }
  if (e.target.id === 'more-now') { nshown += 8; render(last) }
  const f = e.target.closest('[data-filter]'); if (f) { filter = f.dataset.filter; render(last); document.querySelector(`[data-filter="${filter}"]`)?.focus() }
})
document.addEventListener('change', (e) => { if (e.target.id === 'f-who') who = e.target.value; else if (e.target.id === 'f-file') file = e.target.value; else return; const id = e.target.id; render(last); $(id)?.focus() })
document.addEventListener('toggle', (e) => { if (e.target.open && e.target.dataset.task && !e.target.dataset.read) { e.target.dataset.read = 1; detail(e.target).catch(() => { e.target.querySelector('.detail').innerHTML = '<p class="small">Could not read this task from the Hub.</p>' }) } }, true)

async function tick() {
  try {
    last = await load(); render(last)
    put('err', ''); document.body.classList.remove('cold'); lastAt = Date.now() / 1000; $('live').className = 'live'; $('live').lastElementChild.textContent = `Read ${clock(Date.now() / 1000)}, updates on its own`
  } catch (e) {
    const denied = / answered 40[13]/.test(e.message)
    $('live').className = 'live off'; $('live').lastElementChild.textContent = denied ? 'Link expired' : 'Local Hub not answering'
    if (!last) { document.body.classList.add('cold'); $('h1').textContent = denied ? 'This link has expired.' : 'The Hub on this computer is not answering.' }
    put('err', `<p class="err" role="alert">${denied ? 'This page can no longer read the Hub. Run <code>agentscm hub page</code> in a terminal to get a fresh link.' : last ? `The Hub stopped answering. This is what it said at ${clock(lastAt)}; the page keeps trying.` : 'Check that the Hub is running on this computer. The page keeps trying and fills in by itself.'}</p>`)
  }
}
addEventListener('resize', () => { if (last) show(location.hash.slice(1)) })
// A fresh link opened in a tab that already shows the page only changes the fragment: reload to take its token.
addEventListener('hashchange', () => (location.hash.startsWith('#token=') ? location.reload() : show(location.hash.slice(1))))
MARKS = await fetch('/local/marks.json').then((r) => r.json()).catch(() => ({}))
show(location.hash.slice(1)); await tick(); show(location.hash.slice(1))
setInterval(() => { if (!document.hidden) tick() }, 10000)
