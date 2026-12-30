// voice.js — Voice V0: the agent you're chatting with SPEAKS its replies. Offline law: only
// OS-LOCAL voices (localService===true) — remote/Google voices hit the network and are dropped.
// Each agent gets a stable, distinct voice + pitch/rate from its name, so the village has many
// voices. Human override (a per-agent voice) is a later layer (avatars.toml `voice` key); V0
// auto-assigns. STT (mic input) is the next phase. Browsers require a user gesture to start TTS,
// so the dock's 🔊 toggle is what unlocks it.
let _voices = [];
let _enabled = false;

function loadVoices() {
  if (!window.speechSynthesis) return;
  const all = window.speechSynthesis.getVoices() || [];
  _voices = all.filter((v) => v.localService); // OFFLINE: local engines only
}
if (window.speechSynthesis) {
  loadVoices();
  window.speechSynthesis.onvoiceschanged = loadVoices; // voices populate async in Chromium
}

function hashStr(s) {
  let h = 2166136261;
  for (let i = 0; i < String(s).length; i++) { h ^= String(s).charCodeAt(i); h = Math.imul(h, 16777619); }
  return (h >>> 0);
}

export function setVoiceEnabled(on) {
  _enabled = !!on;
  if (!_enabled && window.speechSynthesis) window.speechSynthesis.cancel();
  if (_enabled && !_voices.length) loadVoices();
  return _enabled;
}
export function voiceEnabled() { return _enabled; }
export function localVoiceCount() { return _voices.length; }

// Speak `text` in the stable voice for `key` (the agent label/harness). No-op if disabled or
// no local voices (headless/none-installed degrades silently — operator's browser has OS voices).
export function speak(text, key, preferredName) {
  if (!_enabled || !window.speechSynthesis || !text) return;
  if (!_voices.length) { loadVoices(); if (!_voices.length) return; }
  const h = hashStr(key || 'agent');
  const u = new SpeechSynthesisUtterance(String(text).slice(0, 600));
  // The agent's CHOSEN voice (avatars.toml `voice` = a name/lang substring) wins; else a
  // stable hashed pick so every agent still sounds distinct.
  let voice = null;
  if (preferredName) {
    const want = String(preferredName).toLowerCase();
    voice = _voices.find((v) => (v.name || '').toLowerCase().includes(want))
         || _voices.find((v) => (v.lang || '').toLowerCase().includes(want));
  }
  u.voice = voice || _voices[h % _voices.length];
  u.pitch = 0.8 + (h % 50) / 100;          // 0.80..1.29
  u.rate = 0.9 + ((h >>> 5) % 40) / 100;   // 0.90..1.29
  window.speechSynthesis.speak(u);
}
