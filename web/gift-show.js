// Both operator pages edit the same per-avatar playlist. Never take a clip from a viewer event.
function giftShowEditor(root, endpoint) {
  root.classList.add('gift-show');
  root.innerHTML = `
    <strong>感谢后的表演</strong>
    <select aria-label="谢礼播放方式" class="mode">
      <option value="off">只说谢谢</option>
      <option value="random">随机播放</option>
      <option value="ordered">按指定顺序播放</option>
    </select>
    <div class="choices"></div>
    <div class="program" hidden>
      <div class="range">每次随机
        <input type="number" min="1" aria-label="最少播放数量"> 至
        <input type="number" min="1" aria-label="最多播放数量"> 项
      </div>
      <div class="list"></div>
    </div>
    <div class="bottom"><button type="button" class="save">保存表演</button><span role="status"></span></div>`;
  const el = selector => root.querySelector(selector);
  const mode = el('.mode'), save = el('.save'), note = el('[role=status]');
  const [min,max] = root.querySelectorAll('input');
  let host, catalog = [], items = [], dirty = false, loading = false, request = 0;

  function button(text, title, click) {
    const b = document.createElement('button');
    b.type = 'button';
    b.textContent = text;
    b.title = title;
    b.setAttribute('aria-label', title);
    b.onclick = click;
    return b;
  }
  function changed() {
    dirty = true;
    note.textContent = '尚未保存';
    render();
  }
  function render() {
    const random = mode.value === 'random';
    const count = items.length;
    el('.program').hidden = mode.value === 'off';
    el('.range').hidden = !random;
    min.max = max.max = Math.max(count,1);
    min.value = Math.min(+min.max, Math.max(1, Math.floor(+min.value)));
    max.value = Math.min(+max.max, Math.max(+min.value, Math.floor(+max.value)));
    el('.choices').replaceChildren();
    for (const kind of ['动作','表情','动效']) {
      const group = document.createElement('div');
      group.className = 'group';
      const label = document.createElement('span');
      label.textContent = kind;
      group.append(label);
      for (const c of catalog.filter(c => c.kind === kind)) {
        const selected = items.includes(c.key);
        const b = button(c.label, '添加' + kind + ' ' + c.label, () => {
          if (mode.value === 'off') mode.value = 'ordered';
          items.push(c.key);
          changed();
        });
        b.dataset.key = c.key;
        b.classList.toggle('selected', selected && mode.value !== 'off');
        b.disabled = (random && selected) || count >= 100;
        group.append(b);
      }
      if (group.children.length === 1) group.append('暂无可用素材');
      el('.choices').append(group);
    }
    el('.list').replaceChildren(...items.map((key, i) => {
      const c = catalog.find(v => v.key === key);
      const line = document.createElement('div'), name = document.createElement('span');
      name.textContent = (random ? '' : (i+1)+' · ') + c.kind + ' / ' + c.label;
      line.append(name);
      if (!random) {
        for (const [step, text, title] of [[-1,'↑','上移'],[1,'↓','下移']]) {
          const j = i + step;
          const move = button(text, title + c.label, () => {
            [items[i],items[j]] = [items[j],items[i]];
            changed();
          });
          move.disabled = j < 0 || j >= count;
          line.append(move);
        }
      }
      line.append(button('×','移除'+c.label, () => { items.splice(i,1); changed(); }));
      return line;
    }));
    if (!count) el('.list').textContent = '点上方素材加入列表';
    save.disabled = !dirty || loading || (!count && mode.value !== 'off');
  }

  mode.onchange = () => {
    if (mode.value === 'random') items = [...new Set(items)];
    changed();
  };
  min.onchange = max.onchange = changed;
  async function load(id, refresh = false) {
    if (id === host && (!refresh || dirty || loading)) return;
    const seq = ++request;
    host = id;
    dirty = false;
    root.hidden = !id;
    if (!id) return;
    loading = true;
    root.inert = true;
    note.textContent = '读取中…';
    try {
      const r = await fetch(endpoint + '?avatar=' + encodeURIComponent(id), {cache:'no-store'});
      const {code, data} = await r.json();
      if (seq !== request) return;
      if (!r.ok || code !== 0 || !Array.isArray(data?.choices)) throw Error();
      catalog = data.choices;
      const show = data.show;
      mode.value = show?.mode || 'off';
      items = (show?.items || []).filter(key => catalog.some(c => c.key === key));
      min.value = show?.min || 1;
      max.value = show?.max || 1;
      note.textContent = items.length !== (show?.items.length || 0) ? '已跳过失效素材' : '试播和直播互动共用';
      root.inert = false;
    } catch {
      if (seq !== request) return;
      catalog = items = [];
      mode.value = 'off';
      host = null;
      note.textContent = '无法读取表演，请刷新页面';
    } finally {
      if (seq === request) { loading = false; render(); }
    }
  }
  save.onclick = async () => {
    const seq = request;
    root.inert = true;
    note.textContent = '保存中…';
    try {
      const res = await fetch(endpoint+'?avatar='+encodeURIComponent(host), {
        method:'POST',headers:{'Content-Type':'application/json'},
        body:JSON.stringify({mode:mode.value,items,min:+min.value,max:+max.value})
      });
      const result = await res.json();
      if (seq !== request) return;
      if (!res.ok || result.code !== 0) throw Error();
      dirty = false;
      save.disabled = true;
      note.textContent = '已保存，下次谢礼生效';
    } catch {
      if (seq === request) note.textContent = '保存失败，请刷新并检查主播连接';
    } finally { if (seq === request) root.inert = false; }
  };
  window.addEventListener('focus', () => { if (host) load(host,true); });
  return load;
}
