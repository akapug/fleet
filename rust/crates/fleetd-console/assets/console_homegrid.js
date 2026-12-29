// Home's layout is browser-local presentation, not a write to fleet or its numbers.
// One initialization per drawn grid and one delegated gesture handler; no timers,
// requests, transcript reads or per-tile processes (idle O(0), draw/gesture O(tiles)).
(() => {
  const storageKey = 'fleet.home.tiles.v1';
  function initHomeGrid() {
    const grid = document.querySelector('[data-home-grid]');
    if (!grid || grid.dataset.ready) return;
    grid.dataset.ready = '1';
    const tools = document.querySelector('[data-home-tools]');
    const status = tools.querySelector('[role=status]');
    const customize = tools.querySelector('[data-customize]');
    const hiddenList = tools.querySelector('[data-hidden-tiles]');
    let state = {order: [], hidden: []}, saved = true, drag = null;
    let raw = null;
    try { raw = localStorage.getItem(storageKey); } catch (_) { saved = false; }
    try {
      const value = JSON.parse(raw);
      for (const key of ['order', 'hidden']) if (Array.isArray(value?.[key])) state[key] = [...new Set(value[key].filter(x => typeof x === 'string'))];
    } catch (_) { /* A malformed old preference is ignored, never a lost tile. */ }
    const tiles = new Map();
    for (const link of [...grid.children]) {
      const label = link.querySelector('.lab').textContent;
      const key = link.dataset.homeKey;
      const tile = document.createElement('div');
      tile.className = 'home-tile'; tile.dataset.homeKey = key;
      const controls = document.createElement('div'); controls.className = 'tile-controls';
      const move = document.createElement('button'); move.type = 'button'; move.dataset.move = key;
      move.textContent = 'Move'; move.setAttribute('aria-label', 'Move ' + label);
      move.title = 'Drag, or use arrow keys to reorder';
      const hide = document.createElement('button'); hide.type = 'button'; hide.dataset.hide = key;
      hide.textContent = 'Hide'; hide.setAttribute('aria-label', 'Hide ' + label);
      controls.append(move, hide); link.replaceWith(tile); tile.append(controls, link);
      const show = document.createElement('button'); show.type = 'button'; show.dataset.show = key;
      show.textContent = 'Show ' + label; hiddenList.append(show);
      tiles.set(key, {tile, show, label});
    }
    const original = [...tiles.keys()];
    const keys = () => [...grid.children].map(x => x.dataset.homeKey);
    function order(wanted) { for (const key of [...new Set([...wanted, ...original])]) if (tiles.has(key)) grid.append(tiles.get(key).tile); }
    function visibility(hidden) {
      const set = new Set(hidden);
      for (const [key, row] of tiles) { row.tile.hidden = set.has(key); row.show.hidden = !row.tile.hidden; }
      tools.querySelector('[data-hidden-count]').textContent = [...tiles.values()].filter(x => x.tile.hidden).length;
    }
    function save(message) {
      const current = keys();
      state.order = [...current, ...state.order.filter(x => !tiles.has(x))];
      state.hidden = [...tiles].filter(([, row]) => row.tile.hidden).map(([key]) => key).concat(state.hidden.filter(x => !tiles.has(x)));
      try { localStorage.setItem(storageKey, JSON.stringify(state)); saved = true; } catch (_) { saved = false; }
      status.textContent = message + (saved ? ' Saved in this browser.' : ' This page only: browser storage is unavailable.');
      visibility(state.hidden);
    }
    order(state.order); visibility(state.hidden); tools.hidden = false;
    if (!saved) status.textContent = 'This page only: browser storage is unavailable.';
    customize.onclick = () => {
      const edit = grid.classList.toggle('customizing'); customize.setAttribute('aria-pressed', String(edit));
    };
    tools.querySelector('[data-reset-tiles]').onclick = () => {
      state = {order: [], hidden: []}; order(original); visibility([]); save('Default layout restored.');
    };
    tools.onclick = event => {
      const button = event.target.closest('[data-show]');
      if (button) { tiles.get(button.dataset.show).tile.hidden = false; save('Tile shown.'); customize.focus(); }
    };
    grid.onclick = event => {
      const button = event.target.closest('[data-hide]');
      if (button) { tiles.get(button.dataset.hide).tile.hidden = true; save('Tile hidden.'); customize.focus(); }
    };
    grid.onkeydown = event => {
      const handle = event.target.closest('[data-move]');
      if (!handle || !['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].includes(event.key)) return;
      event.preventDefault();
      const row = tiles.get(handle.dataset.move), visible = [...grid.children].filter(x => !x.hidden);
      const index = visible.indexOf(row.tile), forward = ['ArrowRight', 'ArrowDown'].includes(event.key);
      const target = visible[index + (forward ? 1 : -1)];
      if (target) { grid.insertBefore(row.tile, forward ? target.nextSibling : target); handle.focus(); save(row.label + ' moved.'); }
    };
    grid.onpointerdown = event => {
      const handle = event.target.closest('[data-move]');
      if (!handle || event.button !== 0 || !event.isPrimary) return;
      drag = {handle, tile: tiles.get(handle.dataset.move).tile, before: keys(), id: event.pointerId};
      handle.setPointerCapture(event.pointerId); drag.tile.classList.add('dragging');
    };
    grid.onpointermove = event => {
      if (!drag || event.pointerId !== drag.id) return;
      const target = document.elementFromPoint(event.clientX, event.clientY)?.closest('.home-tile');
      if (target && target.parentNode === grid && target !== drag.tile && !target.hidden) {
        const rows = [...grid.children];
        grid.insertBefore(drag.tile, rows.indexOf(target) > rows.indexOf(drag.tile) ? target.nextSibling : target);
      }
    };
    function finish(event) {
      if (!drag || event.pointerId !== drag.id) return;
      const current = drag; drag = null; current.tile.classList.remove('dragging');
      if (event.type === 'pointercancel') order(current.before);
      else if (keys().join() !== current.before.join()) save('Tile moved.');
      else status.textContent = 'Drag it, or use the arrow keys.';
      if (current.handle.hasPointerCapture(current.id)) current.handle.releasePointerCapture(current.id);
    }
    grid.onpointerup = finish; grid.onpointercancel = finish;
  }
  initHomeGrid(); document.addEventListener('swapped', initHomeGrid);
})();
