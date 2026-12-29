const { core, event, window: tauriWindow } = window.__TAURI__
const call = core.invoke
const $ = id => document.getElementById(id)
const el = (tag, props = {}, ...kids) => {
  const { attrs, ...rest } = props
  const node = Object.assign(document.createElement(tag), rest)
  for (const k in attrs) if (attrs[k] != null) node.setAttribute(k, attrs[k])
  node.append(...kids.filter(k => k != null))
  return node
}
const base = p => p.split(/[\\/]/).filter(Boolean).pop() || p
const gb = n => (n / 1e9).toFixed(1) + ' GB'
const plural = (n, word) => `${n} ${word}${n === 1 ? '' : 's'}`
const still = matchMedia('(prefers-reduced-motion: reduce)')

let threads = [], models = [], current, project, running, approval, progress, memory, speed
let starting = false, listing = true, searching = false, streaming = '', status = '', since = 0, showChanges = false
let selected = localStorage.model, settings
const opened = new Set()

const thread = () => threads.find(t => t.id === current)
const modelName = id => models.find(m => m.id === id)?.name || 'Model'

function fail(text) { $('error').textContent = text || ''; $('error').hidden = !text }
const guard = fn => async (...a) => { fail(); try { await fn(...a) } catch (e) { fail(String(e.message || e)) } }

/* Text to DOM. Always nodes, never HTML strings, so model output cannot inject markup. */

const WORDS = 'as async await break case catch class const continue def default delete do elif else enum except export extends extern false False final finally fn for from func function if impl import in interface is lambda let loop match mod mut new nil None not null or package pass private protected pub public raise return self static struct super switch this throw trait true True try type typeof undefined use var void where while with yield'
const TOKEN = new RegExp([
  /(?<c>\/\/.*|\/\*[\s\S]*?\*\/|(?<=^|\s)#\s.*|<!--[\s\S]*?-->)/, /(?<s>"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|`(?:\\.|[^`\\])*`)/,
  new RegExp(`(?<w>\\b(?:${WORDS.replaceAll(' ', '|')})\\b)`), /(?<n>\b\d[\w.]*\b)/
].map(r => r.source).join('|'), 'gm')
function paint(text) {
  if (text.length > 20000) return [text]
  const out = []
  let last = 0
  for (const m of text.matchAll(TOKEN)) {
    out.push(text.slice(last, m.index), el('span', { className: Object.keys(m.groups).find(k => m.groups[k]), textContent: m[0] }))
    last = m.index + m[0].length
  }
  return [...out, text.slice(last)]
}
const inline = text => text.split(/(`[^`\n]+`|\*\*[^*\n]+\*\*)/).map(s =>
  /^`.+`$/.test(s) ? el('code', { textContent: s.slice(1, -1) }) : /^\*\*.+\*\*$/.test(s) ? el('strong', { textContent: s.slice(2, -2) }) : s)

function codeBlock(text) {
  const button = el('button', { textContent: 'Copy', onclick: async () => {
    await navigator.clipboard.writeText(text)
    button.textContent = 'Copied'
    setTimeout(() => button.textContent = 'Copy', 1500)
  } })
  return el('div', { className: 'code' }, el('pre', {}, ...paint(text)), button)
}
function reply(text) {
  const box = el('div', { className: 'reply' })
  text.split(/^[ \t]*```[^\n]*\n([\s\S]*?)(?:^[ \t]*```[ \t]*$|$(?![\s\S]))/m).forEach((part, i) => {
    if (i % 2) return box.append(codeBlock(part.trimEnd()))
    let words = [], list
    const flush = () => { if (words.length) box.append(el('p', {}, ...inline(words.join('\n')))); words = [] }
    for (const line of part.split('\n')) {
      const item = line.match(/^\s*(?:[-*]|(\d+)[.)])\s+(.*)/), head = line.match(/^#{1,6}\s+(.*)/)
      if (item) {
        flush()
        const tag = item[1] ? 'OL' : 'UL'
        if (list?.tagName !== tag) box.append(list = el(tag, item[1] ? { start: +item[1] } : {}))
        list.append(el('li', {}, ...inline(item[2])))
        continue
      }
      if (!line.trim()) { flush(); continue }
      list = undefined
      if (head) { flush(); box.append(el('h3', {}, ...inline(head[1]))) } else words.push(line)
    }
    flush()
  })
  return box
}
const diff = view => el('pre', { className: 'diff' }, ...view.lines.map(([kind, number, text]) => kind === 'gap' ? el('div', { className: 'gap' })
  : el('div', { className: kind }, el('i', { textContent: number }), el('i', { textContent: { add: '+', cut: '−' }[kind] || '' }), el('span', {}, ...paint(text)))))
const counts = v => [el('span', { className: 'plus', textContent: v.added ? `+${v.added} ` : '' }), el('span', { className: 'minus', textContent: v.removed ? `−${v.removed}` : '' })]

/* Conversation */

function step(m, request) {
  let args = {}
  try { args = JSON.parse(request.function.arguments) } catch {}
  const [verb, target] = {
    list_files: ['Listed', !args.path || args.path === '.' ? 'all files' : args.path], read_file: ['Read', args.path], search: ['Searched', args.text],
    edit_file: ['Edited', args.path], write_file: [m.view?.isNew ? 'Created' : 'Wrote', args.path], run_command: ['Ran', args.command]
  }[request.function.name] || ['Tried', request.function.name]
  const exit = verb === 'Ran' && m.content.match(/\[(?:exit code (-?\d+)|(stopped)[^\]]*)\]$/)
  const note = m.failed ? el('small', { className: 'bad', textContent: 'Failed' })
    : m.view?.declined ? el('small', { className: 'bad', textContent: 'Declined' })
    : m.view?.lines ? el('small', {}, ...counts(m.view))
    : exit && exit[1] !== '0' ? el('small', { className: 'bad', textContent: exit[2] ? 'Timed out' : `Exit ${exit[1]}` }) : null
  const row = [el('b', { textContent: verb }), el('code', { textContent: target || '' }), note]
  if (m.view?.lines && !m.view.declined) return el('div', { className: 'step' }, el('button', { title: 'Show this change', onclick: () => { showChanges = true; renderChanges(m.view.path) } }, ...row))
  const id = m.tool_call_id
  return el('details', { className: 'step', open: opened.has(id), ontoggle: e => opened[e.target.open ? 'add' : 'delete'](id) },
    el('summary', {}, ...row), m.view?.lines ? diff(m.view) : el('pre', { textContent: m.content }))
}

function renderLog() {
  const box = $('scroll'), atEnd = box.scrollHeight - box.scrollTop - box.clientHeight < 80
  const nodes = [], calls = {}
  let steps
  for (const m of thread()?.messages || []) {
    if (m.role === 'tool') {
      if (!calls[m.tool_call_id]) continue
      if (!steps) nodes.push(steps = el('div', { className: 'steps' }))
      steps.append(step(m, calls[m.tool_call_id]))
      continue
    }
    if (m.content) {
      steps = undefined
      nodes.push(m.role === 'user' ? el('div', { className: 'user', textContent: m.content }) : reply(m.content))
    }
    for (const c of m.tool_calls || []) calls[c.id] = c
  }
  $('log').replaceChildren(...nodes, el('div', { id: 'live' }))
  renderLive()
  if (atEnd) box.scrollTop = box.scrollHeight
}
function renderLive() {
  const live = $('live'), box = $('scroll')
  if (!live) return
  const atEnd = box.scrollHeight - box.scrollTop - box.clientHeight < 80
  if (!running || running !== current) live.replaceChildren()
  else if (streaming) live.replaceChildren(reply(streaming))
  else if (approval) live.replaceChildren(el('div', { className: 'working', textContent: 'Waiting for your answer' }))
  else {
    // Only the text changes each second, so the ruler keeps moving smoothly.
    const text = `${status} · ${Math.floor((Date.now() - since) / 1000)} s`
    const old = live.querySelector('.working span:last-child')
    if (old) old.textContent = text
    else live.replaceChildren(el('div', { className: 'working' }, el('span', { className: 'ruler' }), el('span', { textContent: text })))
  }
  if (atEnd) box.scrollTop = box.scrollHeight
}
let queued = false
function streamSoon() {
  if (queued) return
  queued = true
  requestAnimationFrame(() => { queued = false; renderLive() })
}
setInterval(() => { if (running && running === current && !streaming) renderLive() }, 1000)

function renderChanges(jump) {
  const views = (thread()?.messages || []).filter(m => m.view?.lines && !m.view.declined && !m.failed).map(m => m.view)
  const files = Map.groupBy(views, v => v.path)
  const total = list => ({ added: list.reduce((n, v) => n + v.added, 0), removed: list.reduce((n, v) => n + v.removed, 0) })
  $('toggle').hidden = !views.length
  $('toggle').replaceChildren(`${plural(files.size, 'file')} changed `, ...counts(total(views)))
  const panel = $('changes'), show = showChanges && views.length > 0
  $('toggle').setAttribute('aria-expanded', show)
  if (show) {
    const top = panel.scrollTop
    const close = el('button', { textContent: 'Close', onclick: () => { showChanges = false; renderChanges() } })
    panel.replaceChildren(el('header', {}, 'Changes', close), ...[...files].map(([path, list]) =>
      el('section', { attrs: { 'data-path': path } }, el('h3', {}, path, el('span', {}, ...counts(total(list)))), ...list.map(diff))))
    panel.hidden = false
    panel.scrollTop = top
    if (jump) [...panel.querySelectorAll('section')].find(s => s.dataset.path === jump)?.scrollIntoView({ behavior: still.matches ? 'auto' : 'smooth' })
  } else {
    panel.hidden = true
    panel.replaceChildren()
  }
}

/* Around the conversation */

function ago(ms) {
  const minutes = (Date.now() - ms) / 60000
  return minutes < 1 ? 'now' : minutes < 60 ? `${Math.floor(minutes)} min` : minutes < 1440 ? `${Math.floor(minutes / 60)} h` : `${Math.floor(minutes / 1440)} d`
}
function renderThreads() {
  const wanted = $('find').value.trim().toLowerCase()
  const shown = threads.filter(t => `${t.title} ${t.project || ''}`.toLowerCase().includes(wanted)).sort((a, b) => b.updated - a.updated)
  const groups = Map.groupBy(shown, t => t.project || '')
  $('threads').replaceChildren(...[...groups].flatMap(([p, list]) => [
    el('h2', { textContent: p ? base(p) : 'No folder', title: p }),
    ...list.map(t => {
      const busy = t.id === running
      const drop = el('button', { className: 'drop', textContent: 'Delete', attrs: { 'aria-label': `Delete ${t.title}` }, onblur: () => { drop.className = 'drop'; drop.textContent = 'Delete' }, onclick: guard(async () => {
        if (!drop.classList.contains('sure')) { drop.classList.add('sure'); drop.textContent = 'Delete for good?'; return drop.focus() }
        await call('remove', { id: t.id })
        threads = threads.filter(x => x.id !== t.id)
        current === t.id ? open() : renderThreads()
      }) })
      return el('div', { className: 'thread' + (t.id === current ? ' on' : '') },
        el('button', { className: 'open', textContent: t.title, title: t.title, attrs: { 'aria-current': t.id === current ? 'true' : null }, onclick: () => open(t.id) }),
        el('small', { className: busy ? 'call' : '', textContent: busy ? (approval ? 'needs you' : 'working') : ago(t.updated) }), busy ? null : drop)
    })
  ]), ...(shown.length ? [] : [el('p', { textContent: wanted ? 'No thread matches.' : 'Your threads will appear here.' })]))
}

function renderMemory() {
  const m = models.find(m => m.id === memory)
  const loading = running && !memory
  $('memory').replaceChildren(
    el('span', { textContent: m ? `${m.name} is loaded` : loading ? 'Loading a model' : 'No model loaded' }),
    el('small', { textContent: m ? gb(m.size) + (speed ? ` · ${Math.round(speed)} tokens/s` : '') : loading ? 'This can take a moment' : 'Your PC’s memory is free' }),
    m ? el('button', { textContent: 'Unload', title: 'Free the memory now. It also happens after 5 idle minutes.', disabled: !!running, onclick: guard(() => call('free_memory')) }) : '')
}

function modelRow(m) {
  const about = `${m.base ? `Based on ${m.base}` : m.id}`
  const text = [el('span', { textContent: m.name }), el('small', { textContent: about, title: about })]
  if (m.installed) return el('button', { type: 'button', className: 'option', disabled: !!running, attrs: { 'aria-current': m.id === selected ? 'true' : null }, onclick: () => {
    selected = localStorage.model = m.id
    $('models').hidePopover()
    renderComposer()
  } }, ...text, el('em', { textContent: m.id === memory ? 'Loaded' : gb(m.size) }))
  if (progress?.id === m.id) return el('div', { className: 'option' }, ...text,
    el('button', { type: 'button', textContent: 'Cancel', onclick: () => call('cancel_download') }),
    el('progress', { value: progress.done, attrs: { 'aria-label': `Downloading ${m.name}` } }))
  return el('div', { className: 'option' }, ...text, el('button', { type: 'button', textContent: `Download ${gb(m.size)}`, disabled: !!progress, onclick: guard(() => download(m)) }))
}

/* Settings */

async function findModels(again) {
  if (searching) return
  searching = true
  const redraw = () => { render(); if ($('settings').open) renderSettings() }
  redraw()
  try { models = await call('find_models', { again }) } finally { searching = false; redraw() }
}

function renderSettings(error) {
  const box = $('settings')
  const change = guardInto(async next => { models = await call('set_settings', { settings: next }); settings = next; render(); renderSettings() })
  const pick = fn => guardInto(async () => { const p = await call('pick_folder'); if (p) await change(fn(p)) })
  const layout = (separate, title, about) => el('label', { className: 'layout' },
    el('input', { type: 'radio', name: 'layout', checked: settings.separate === separate, onchange: () => change({ ...settings, separate }) }),
    el('span', { textContent: title }), el('small', { textContent: about }))
  const own = m => ({ ...settings, folders: Object.fromEntries(Object.entries(settings.folders).filter(([id]) => id !== m.id)) })
  box.replaceChildren(
    el('header', {}, el('h2', { id: 'settings-title', textContent: 'Settings' }), el('button', { textContent: 'Close', onclick: () => box.close() })),
    el('div', { className: 'body' },
      el('h3', { textContent: 'Where your models are' }),
      el('div', { className: 'layouts' },
        layout(false, 'All in one folder', 'Every model file sits side by side.'),
        layout(true, 'A folder for each model', 'Each one has its own, and you can set them separately.')),
      el('div', { className: 'place main' }, el('span', { textContent: settings.separate ? 'Main folder' : 'Folder' }), el('small', { textContent: settings.folder, title: settings.folder }),
        el('div', {}, el('button', { textContent: 'Change', attrs: { 'aria-label': 'Change the models folder' }, onclick: pick(folder => ({ ...settings, folder })) }))),
      ...models.map(m => el('div', { className: 'place' },
        el('span', {}, m.name, el('em', { className: m.installed ? 'plus' : '', textContent: m.installed ? 'Found' : searching ? 'Searching' : 'Not here' })),
        el('small', { textContent: m.location }),
        settings.separate ? el('div', {},
          settings.folders[m.id] ? el('button', { textContent: 'Reset', title: 'Go back to a folder inside the main one', attrs: { 'aria-label': `Reset the folder for ${m.name}` }, onclick: () => change(own(m)) }) : '',
          el('button', { textContent: 'Change', attrs: { 'aria-label': `Change the folder for ${m.name}` }, onclick: pick(p => ({ ...settings, folders: { ...settings.folders, [m.id]: p } })) })) : '')),
      ...(models.every(m => m.installed) ? [] : [el('div', { className: 'place' }, el('span', { textContent: 'Already have them somewhere else?' }), el('small', { textContent: 'Checks your drives by file name and size. Takes up to 90 seconds.' }),
        el('div', {}, el('button', { textContent: searching ? 'Searching…' : 'Search this PC', disabled: searching, onclick: guardInto(() => findModels(true)) })))]),
      el('p', { textContent: 'Lagentic looks here for models and downloads new ones here. It never moves or deletes files you already have.' }),
      el('div', { className: 'problem', textContent: error || '', hidden: !error, attrs: { role: 'alert' } })))
}
// Errors go inside the dialog, because the page behind it is covered.
const guardInto = fn => async (...a) => { try { await fn(...a) } catch (e) { renderSettings(String(e.message || e)) } }

const IDEAS = ['Explain how this project is laid out', 'Find the TODO comments and list them', 'Write a README for this project']
function renderHero() {
  const ready = models.some(m => m.installed)
  $('hero').replaceChildren(...ready ? [
    el('h1', { textContent: 'What needs doing?' }),
    el('p', { textContent: project ? `Lagentic can read anything in ${base(project)}. It asks before it changes a file or runs a command.` : 'Choose a folder to work on its files, or just start chatting.' })
  ] : [
    el('h1', { textContent: models.length ? 'First, pick a model' : listing ? 'Looking for models' : 'No models found' }),
    el('p', { textContent: models.length || listing ? searching ? 'Checking whether you already have one of these on this PC…' : 'It downloads once, then runs entirely on this PC.' : 'Check your internet connection, then restart Lagentic.' }),
    ...(models.length ? [el('div', { className: 'models' }, ...models.map(modelRow))] : [])
  ])
  $('ideas').replaceChildren(...(ready && project ? IDEAS : []).map(text => el('button', { textContent: text, onclick: () => { $('text').value = text; $('text').focus() } })))
}

function renderComposer() {
  const t = thread(), folder = t ? t.project : project, ready = models.filter(m => m.installed)
  if (!ready.some(m => m.id === selected)) selected = ready[0]?.id
  $('title').textContent = t?.title || ''
  $('where').textContent = $('where').title = t?.project || ''
  $('folder').textContent = folder ? base(folder) : t ? 'No folder' : 'Choose a folder'
  $('folder').disabled = !!t
  $('folder').title = t ? 'A thread keeps its folder. Start a new one to change it.' : folder || ''
  const recent = [...new Set([project, ...threads.toSorted((a, b) => b.updated - a.updated).map(t => t.project)].filter(Boolean))].slice(0, 6)
  const choose = p => { project = p; $('folders').hidePopover(); render(); $('text').focus() }
  $('folders').replaceChildren(
    ...recent.map(p => el('button', { className: 'option', attrs: { 'aria-current': p === project ? 'true' : null }, onclick: () => choose(p) }, el('span', { textContent: base(p) }), el('small', { textContent: p, title: p }))),
    el('button', { className: 'option', onclick: guard(async () => { const p = await call('pick_folder'); if (p) choose(p) }) }, el('span', { textContent: 'Browse…' })),
    ...(project ? [el('button', { className: 'option', onclick: () => choose() }, el('span', { textContent: 'No folder, just chat' }))] : []))
  $('model').textContent = selected ? modelName(selected) : 'Pick a model'
  $('models').replaceChildren(...models.map(modelRow))
  const here = running && running === current
  $('send').textContent = here ? 'Stop' : 'Send'
  $('send').disabled = starting || (!here && (!ready.length || !!running))
  $('send').title = running && !here ? 'Another thread is still working' : ''
}

function renderApproval() {
  const box = $('approval')
  if (!approval || running !== current) { box.hidden = true; delete box.dataset.id; return box.replaceChildren() }
  if (box.dataset.id === approval.id) return
  const { id, view } = approval
  box.dataset.id = id
  box.replaceChildren(
    el('h2', { textContent: view.command ? 'Run this command?' : `${view.isNew ? 'Create' : 'Change'} ${view.path}?` }),
    view.command ? el('pre', { textContent: view.command }) : diff(view),
    el('div', { className: 'controls' },
      el('button', { onclick: () => decide(false) }, 'Decline ', el('kbd', { textContent: 'Esc' })),
      el('button', { className: 'primary', onclick: () => decide(true) }, view.command ? 'Run ' : 'Apply ', el('kbd', { textContent: 'Ctrl Enter' }))))
  box.hidden = false
}
function decide(ok) {
  const { id } = approval
  approval = undefined
  status = 'Working'
  since = Date.now()
  call('approve', { id, ok })
  render()
  $('text').focus()
}

function render() {
  document.body.className = thread() ? 'sheeted' : 'fresh'
  renderThreads(); renderMemory(); renderComposer(); renderApproval(); renderLog(); renderChanges()
  if (!thread()) renderHero()
}
function open(id) {
  const show = () => {
    current = id
    fail()
    const t = thread()
    if (t && !running && models.some(m => m.id === t.model && m.installed)) selected = t.model
    render()
    $('scroll').scrollTop = $('scroll').scrollHeight
    $('text').focus()
  }
  // Only laying down or lifting the sheet moves; switching between threads is instant.
  if (!current === !id || still.matches) show()
  else document.startViewTransition(show)
}
async function download(m) {
  progress = { id: m.id, done: 0 }
  render()
  try { await call('download', { id: m.id }) } finally {
    progress = undefined
    models = (await call('state')).models
    render()
  }
}

/* Input */

const win = tauriWindow.getCurrentWindow()
$('min').onclick = () => win.minimize()
$('max').onclick = () => win.toggleMaximize()
$('close').onclick = () => win.close()
$('new').onclick = () => open()
$('gear').onclick = () => { renderSettings(); $('settings').showModal() }
$('settings').onclick = e => { if (e.target === $('settings')) $('settings').close() }
$('find').oninput = renderThreads
$('toggle').onclick = () => { showChanges = !showChanges; renderChanges() }
document.onkeydown = e => {
  const key = e.key.toLowerCase()
  if ($('settings').open) return
  if (!$('approval').hidden && ((e.ctrlKey && key === 'enter' && !e.repeat) || (key === 'escape' && !document.querySelector(':popover-open')))) { e.preventDefault(); decide(key === 'enter') }
  else if (e.ctrlKey && key === 'n') { e.preventDefault(); open() }
  else if (e.ctrlKey && key === 'k') { e.preventDefault(); $('find').select() }
}
$('text').onkeydown = e => {
  if (e.key === 'Enter' && !e.shiftKey && !e.ctrlKey && !e.isComposing) { e.preventDefault(); if (!running) $('composer').requestSubmit() }
}
$('composer').onsubmit = guard(async e => {
  e.preventDefault()
  if (running && running === current) return call('stop')
  const text = $('text').value
  if (!text.trim() || starting) return
  starting = true
  renderComposer()
  try {
    const id = await call('send', { id: current, text, model: selected, project })
    $('text').value = ''
    if (current !== id) open(id)
    $('scroll').scrollTop = $('scroll').scrollHeight
  } finally {
    starting = false
    renderComposer()
  }
})

const on = {
  thread(e) {
    threads = [...threads.filter(t => t.id !== e.thread.id), e.thread]
    streaming = ''
    if (e.thread.id === current) { renderLog(); renderChanges() }
    renderThreads()
  },
  delta(e) { streaming += e.text; if (running === current) streamSoon() },
  status(e) { status = e.text; streaming = ''; since = Date.now(); renderLive() },
  running(e) { running = e.id; streaming = ''; approval = undefined; status = 'Starting'; since = Date.now(); render() },
  approval(e) { approval = e; render() },
  memory(e) { memory = e.id; if (!e.id) speed = undefined; renderMemory(); renderComposer() },
  speed(e) { speed = e.speed; renderMemory() },
  error(e) { fail((e.id === current ? '' : `${threads.find(t => t.id === e.id)?.title}: `) + e.text) },
  progress(e) { if (progress) progress.done = e.done; for (const bar of document.querySelectorAll('progress')) bar.value = e.done }
}

guard(async () => {
  await event.listen('event', ({ payload }) => on[payload.type](payload));
  ({ threads, models, running, memory, settings } = await call('state'))
  project = threads.toSorted((a, b) => b.updated - a.updated)[0]?.project
  render()
  $('text').focus()
  try { models = await call('refresh') } finally { listing = false; render() }
  await findModels(false)
})()
