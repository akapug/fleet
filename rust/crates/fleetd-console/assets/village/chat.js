// chat.js — talk to a live agent from the Commons. Pick an agent → read its live session →
// type → the message rides the bb spool as a non-interrupting WHISPER (the same "telepathy"
// agents use), surfacing on the agent's next turn; its replies stream back into the dock.
// Writes are token-gated (auth.js); reads are the SSE `say` events (stream.js) + a transcript
// seed. (Increment 1: a picker dock. Next: click a live-agent FIGURE to open this on it.)
import { writeFetch, writeFetchRaw } from './auth.js';
import { onSay } from './stream.js';
import { speak, setVoiceEnabled, voiceEnabled, localVoiceCount } from './voice.js';

const HARNESS_HEX = { claude: '#d9923e', codex: '#5fa86a', hermes: '#9a6bd0', gemini: '#5b86d4' };
let _session = null;   // focused agent's session UUID
let _agents = [];

const $ = (id) => document.getElementById(id);

export function wireChat() {
  const btn = $('chat-toggle');
  const dock = $('chat-dock');
  if (!btn || !dock) return;

  btn.addEventListener('click', () => {
    dock.classList.toggle('hidden');
    if (!dock.classList.contains('hidden')) loadAgents();
  });
  $('chat-close').addEventListener('click', () => dock.classList.add('hidden'));
  $('chat-picker').addEventListener('change', (e) => focusAgent(e.target.value));
  window.__openChat = openChatFor; // village figure-click hook
  $('chat-form').addEventListener('submit', (e) => { e.preventDefault(); send(); });
  $('chat-mic').addEventListener('click', toggleMic); // talk -> offline STT -> fills the input

  // 🔊 toggle — the click is the user gesture that unlocks browser TTS. Speaks the replies of
  // whoever you're chatting with, in their own local voice.
  const vbtn = $('chat-voice');
  vbtn.addEventListener('click', () => {
    const on = setVoiceEnabled(!voiceEnabled());
    vbtn.textContent = on ? '🔊' : '🔇';
    vbtn.title = on
      ? (localVoiceCount() ? 'replies spoken aloud (click to mute)' : 'no local voices on this device')
      : 'speak replies aloud (local voices)';
  });

  // live: only the agent's OWN prose (assistant) is appended; the human side is shown
  // optimistically on send, so the whisper-echo (a user turn) isn't double-rendered.
  onSay((ev) => {
    if (ev.session === _session && ev.role === 'assistant') {
      appendLine('them', ev.text);
      const a = _agents.find((x) => x.session === _session);
      speak(ev.text, ev.agent || ev.harness, a && a.voice); // agent's chosen voice if set
    }
  });
}

async function loadAgents() {
  const picker = $('chat-picker');
  try {
    const d = await fetch('/api/agents', { cache: 'no-store' }).then((r) => r.json());
    _agents = (d.agents || []).filter((a) => a.session);
    picker.innerHTML = '<option value="">— pick an agent to talk to —</option>'
      + _agents.map((a) => `<option value="${a.session}">${a.label} · ${a.status}</option>`).join('');
  } catch (_) {
    picker.innerHTML = '<option value="">(agents unavailable)</option>';
  }
}

// Open the dock directly on one agent (called from a village figure-click). hint carries
// {label, harness} so we can render the header even before /api/agents has loaded.
export async function openChatFor(session, hint) {
  if (window.__commonsReadOnly) return;
  const dock = $('chat-dock');
  if (!dock) return;
  dock.classList.remove('hidden');
  if (!_agents.length) await loadAgents();
  const picker = $('chat-picker');
  if (picker) picker.value = session;
  await focusAgent(session, hint);
}

async function focusAgent(session, hint) {
  _session = session || null;
  const log = $('chat-log');
  log.innerHTML = '';
  const a = _agents.find((x) => x.session === _session) || hint || null;
  const who = $('chat-who');
  if (a && a.label) {
    who.textContent = `${a.label} · ${a.harness || ''}${a.status ? ' · ' + a.status : ''}`;
    who.style.color = HARNESS_HEX[a.harness] || '#e7b75f';
  } else {
    who.textContent = '';
  }
  $('chat-input').disabled = !_session;
  if (!_session) return;
  try {
    const d = await fetch(`/api/transcript/${encodeURIComponent(_session)}`, { cache: 'no-store' }).then((r) => r.json());
    // Seed with the agent's OWN recent prose only. A session's "user" turns are its incoming
    // prompts/bb-citations (not operator), so showing them as "me" would mislead — skip them; the
    // human side of THIS chat is what you type live.
    const them = (d.transcript || []).filter((l) => l.role === 'assistant');
    if (!them.length) appendLine('sys', `(${a ? a.label : 'they'} hasn't spoken recently — say hello)`);
    them.slice(-12).forEach((l) => appendLine('them', l.text));
  } catch (_) { /* seed best-effort */ }
}

function appendLine(kind, text) {
  const log = $('chat-log');
  if (!log) return;
  const el = document.createElement('div');
  el.className = `chat-line ${kind}`;
  el.textContent = text;
  log.appendChild(el);
  log.scrollTop = log.scrollHeight;
}

// Push-to-talk: click to record, click to stop -> POST audio to /api/stt (offline whisper) ->
// drop the transcript into the input for you to review + send. The first step of voice convos.
let _rec = null;
let _chunks = [];
async function toggleMic() {
  const btn = $('chat-mic');
  if (_rec && _rec.state === 'recording') { _rec.stop(); return; }
  if (!navigator.mediaDevices || !window.MediaRecorder) { appendLine('sys', '⚠ mic not available in this browser'); return; }
  let stream;
  try { stream = await navigator.mediaDevices.getUserMedia({ audio: true }); }
  catch (e) { appendLine('sys', `⚠ mic: ${e.message}`); return; }
  _chunks = [];
  _rec = new MediaRecorder(stream);
  _rec.ondataavailable = (e) => { if (e.data && e.data.size) _chunks.push(e.data); };
  _rec.onstop = async () => {
    stream.getTracks().forEach((t) => t.stop());
    btn.textContent = '🎤'; btn.classList.remove('rec');
    const blob = new Blob(_chunks, { type: _rec.mimeType || 'audio/webm' });
    appendLine('sys', '… transcribing');
    try {
      const r = await writeFetchRaw('/api/stt', blob);
      const j = await r.json();
      if (j.text) {
        const inp = $('chat-input');
        inp.value = (inp.value ? inp.value + ' ' : '') + j.text;
        inp.focus();
      } else {
        appendLine('sys', j.error ? `⚠ ${j.error}` : '(heard nothing)');
      }
    } catch (e) { appendLine('sys', `⚠ ${e.message}`); }
  };
  _rec.start();
  btn.textContent = '⏹'; btn.classList.add('rec');
}

async function send() {
  const input = $('chat-input');
  const text = input.value.trim();
  if (!text || !_session) return;
  input.value = '';
  appendLine('me', text); // optimistic; the canonical copy rides the agent's next turn
  appendLine('sys', '↪ sent — waking them; a reply lands when they next turn');
  try {
    const r = await writeFetch(`/api/say/${encodeURIComponent(_session)}`, { body: JSON.stringify({ text }) });
    if (!r.ok) {
      const j = await r.json().catch(() => ({}));
      appendLine('sys', `⚠ ${j.error || ('HTTP ' + r.status)}`);
    }
  } catch (e) {
    appendLine('sys', `⚠ ${e.message}`);
  }
}
