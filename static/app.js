/* debian-UI - Frontend Logic */

let currentTab = 'dashboard';
let term = null;
let ws = null;
let fitAddon = null;
let refreshInterval = null;
let wifiStatusData = null;
let selectedWifiNetwork = null;
let pendingTerminalCwd = null;
let terminalExitNotified = false;
// --- リモートデスクトップ (VNC / この PC 専用) ---
let rdpModule = null;
let rdpSession = null;
let rdpInputAbort = null;
let rdpConnected = false;
let rdpResizeObserver = null;
let vncConnected = false;

// リモート操作の認証情報はブラウザの localStorage にのみ保持する。
// gitリポジトリ / サーバー上のファイルには書き込まないため push 対象外。
const RDP_USER_KEY = 'debianui_rdp_username';
const RDP_PASSWORD_KEY = 'debianui_rdp_password';
const RDP_SAVE_PASSWORD_KEY = 'debianui_rdp_save_password';
const RDP_VIEWMODE_KEY = 'debianui_rdp_viewmode';
const RDP_RESOLUTION_KEY = 'debianui_rdp_resolution';
const VNC_SIZE_KEY = 'debianui_vnc_size';

const TERM_SESSION_KEY = 'debianui_terminal_session';
const TERM_SESSION_RE = /^[A-Za-z0-9_-]{8,64}$/;

// --- Tab Navigation ---
// すべての連携アプリを debian-UI と同一オリジンで右ペインに埋め込むため、
// 別タブを開く外部ツールはなくなった (互換のため空セットを残す)。
const EXTERNAL_TABS = new Set([]);
document.querySelectorAll('.nav-links li').forEach(li => {
  li.addEventListener('click', () => {
    // 外部ツールは別タブ/別画面で開くのみで、コンテンツ切替は行わない
    if (EXTERNAL_TABS.has(li.dataset.tab)) return;
    switchTab(li.dataset.tab);
  });
});

function toggleSidebar() {
  const collapsed = document.body.classList.toggle('sidebar-collapsed');
  document.querySelectorAll('.nav-links li, .btn-sidebar').forEach(el => {
    if (collapsed) {
      const label = el.querySelector('span');
      if (label) el.title = label.textContent.trim();
    } else {
      el.removeAttribute('title');
    }
  });
}

function switchTab(tab) {
  if (EXTERNAL_TABS.has(tab)) return;
  const target = document.getElementById(`tab-${tab}`);
  if (!target) return;
  currentTab = tab;
  document.querySelectorAll('.nav-links li').forEach(l => l.classList.toggle('active', l.dataset.tab === tab));
  document.querySelectorAll('.tab-content').forEach(t => t.classList.toggle('active', t.id === `tab-${tab}`));
  // 埋め込みアプリのときだけ幅の上限を外す
  const contentEl = document.querySelector('.content');
  if (contentEl) {
    contentEl.classList.toggle(
      'embedded-app-active',
      ['selfcode', 'diskmanager', 'selfex', 'vmmanager', 'easyincus'].includes(tab)
    );
  }

  // Load data for the tab
  if (tab === 'dashboard') loadDashboard();
  else if (tab === 'services') loadServices();
  else if (tab === 'packages') {} // Don't auto-check
  else if (tab === 'ports') {} // Don't auto-scan
  else if (tab === 'terminal') {
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      connectTerminal();
    } else if (fitAddon) {
      setTimeout(() => fitAddon.fit(), 50);
    }
  } else if (tab === 'wifi') {
    loadWifiStatus();
  } else if (tab === 'disks') {
    loadDisks();
  } else if (tab === 'grub') {
    loadGrub();
  } else if (tab === 'backup') {
    loadBackupPage();
  } else if (tab === 'timeshift') {
    loadTimeshiftPage();
  } else if (tab === 'apps') {
    loadAppsPage();
  } else if (tab === 'ai-browser') {
    loadAiBrowserPage();
  } else if (tab === 'remotedesktop') {
    loadRemoteDesktopPage();
  } else if (tab === 'selfcode') {
    loadSelfcodePage();
  } else if (tab === 'diskmanager') {
    loadDiskManagerPage();
  } else if (tab === 'selfex') {
    loadSelfexPage();
  } else if (tab === 'vmmanager') {
    loadVMManagerPage();
  } else if (tab === 'easyincus') {
    loadEasyIncusPage();
  } else if (tab === 'fleet') {
    loadFleetPage();
  }
}

// 「debian-UIリフレッシュ」ボタンは location.reload() (ブラウザリロード) で新版の
// HTML/app.js も確実に再取得する。そのためこの関数は廃止した。

async function restartDebianUI(auto = false) {
  // auto=true の場合は確認ダイアログを出さずに再起動する (アップデート完了後の自動連携用)
  if (!auto && !confirm('debian-UIを再起動しますか？')) return false;
  try {
    const resp = await fetch('/api/debianui/restart', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      if (!auto) {
        showStatus('debian-UIを再起動しました。3秒後にページを更新します。', 'success');
        setTimeout(() => location.reload(), 3000);
      }
      return true;
    } else {
      showStatus(`再起動に失敗しました: ${data.errors || data.stderr}`, 'error');
      return false;
    }
  } catch (e) {
    showStatus(`再起動エラー: ${e.message}`, 'error');
    return false;
  }
}

// 再起動後の復旧待ち (アップデート完了後の自動連携用)
async function waitForDebianUI(timeoutMs = 60000) {
  const start = Date.now();
  // 再起動開始直後は旧プロセスがまだ応答するため、少し待ってから確認する
  await new Promise(r => setTimeout(r, 4000));
  while (Date.now() - start < timeoutMs) {
    try {
      const resp = await fetch('/api/system/info', { cache: 'no-store' });
      if (resp.ok) return true;
    } catch (e) {
      // 再起動中は接続失敗するので継続する
    }
    await new Promise(r => setTimeout(r, 2000));
  }
  return false;
}

// アップデート完了後の自動連携: 再起動 → リフレッシュ → リロード
async function autoRestartAndRefreshAfterUpdate(appSummary = '', hasAppFailure = false) {
  showStatus(`アップデート完了！${appSummary}自動で「debian-UI再起動」を実行します...`, hasAppFailure ? 'error' : 'success');
  const ok = await restartDebianUI(true);
  if (!ok) {
    showStatus('自動再起動に失敗しました。サイドバーの「debian-UI再起動」を手動で実行してください', 'error');
    return;
  }
  showStatus('debian-UIを再起動中...復旧後に自動でリフレッシュします', 'info');
  const back = await waitForDebianUI(60000);
  if (!back) {
    showStatus('再起動コマンドを送信しました。ページを手動で更新してください', 'info');
    setTimeout(() => location.reload(), 2000);
    return;
  }
  showStatus('再起動完了！ページを再読み込みします', 'success');
  // 新版の app.js/index.html を確実に取得するためリロードする
  setTimeout(() => location.reload(), 1000);
}

async function rebootSystem() {
  if (!confirm('PC（サーバー本体）を再起動しますか？\n再起動中はサーバーおよびdebian-UIへの接続が一時的に切断されます。')) return;
  try {
    const resp = await fetch('/api/system/reboot', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      showStatus('PCの再起動を開始しました。しばらく待ってから再度アクセスしてください。', 'info');
    } else {
      showStatus(`PC再起動に失敗しました: ${data.message || data.errors}`, 'error');
    }
  } catch (e) {
    showStatus('PCの再起動コマンドを送信しました。サーバーが再起動中です...', 'info');
  }
}

// ===== debian-UI update =====
let debianuiUpdateState = null; // { t, phase }

async function updateDebianUI() {
  if (!confirm('debian-UIを更新しますか？\nGitHubから最新版を取得してセットアップします。\n\n・インストール済みの同梱アプリ (selfcode / Easy Incus / selfEx) も自動更新します\n・完了まで数分かかる場合があります\n・完了後は自動で「debian-UI再起動」→「debian-UIリフレッシュ」を実行します')) return;

  showStatus('アップデートを開始しています...', 'info');
  try {
    const resp = await fetch('/api/system/selfupdate', { method: 'POST' });
    const data = await resp.json();
    if (!data.success) {
      showStatus(data.message || 'アップデートを開始できませんでした', 'error');
      return;
    }
  } catch (e) {
    showStatus(`アップデート開始エラー: ${e.message}`, 'error');
    return;
  }
  debianuiUpdateState = { t: Date.now(), phase: 'watching' };
  showStatus('アップデート実行中... このページを開いたままお待ちください', 'info');
  pollServuiUpdate();
}

function pollServuiUpdate() {
  const st = debianuiUpdateState;
  if (!st || st.phase !== 'watching') return;
  fetch('/api/system/selfupdate/status', { cache: 'no-store' })
    .then(r => {
      if (!r.ok) throw new Error('not ok');
      return r.json();
    })
    .then(data => {
      if (!st || st.phase !== 'watching') return;
      if (data.done && !data.running) {
        st.phase = 'done';
        // 同梱アプリの sync 結果 (更新済み / スキップ / 失敗) を完了表示に含める
        const apps = Array.isArray(data.apps) ? data.apps : [];
        const appStatusLabel = { success: '更新済み', skipped: 'スキップ (未インストール)', failed: '失敗' };
        const appSummary = apps.length
          ? `同梱アプリ: ${apps.map(a => `${a.label} ${appStatusLabel[a.status] || a.status}`).join(' / ')}。`
          : '';
        // アップデート完了後は自動で再起動→リフレッシュを実行する
        autoRestartAndRefreshAfterUpdate(appSummary, apps.some(a => a.status === 'failed'));
        return;
      }
      if (!data.running && !data.done) {
        st.phase = 'done';
        const lastLine = (data.log || '').trim().split('\n').filter(Boolean).pop() || '';
        showStatus(`アップデートに失敗しました ${lastLine.slice(0, 120)}`, 'error');
        return;
      }
      if (Date.now() - st.t > 15 * 60 * 1000) {
        st.phase = 'done';
        showStatus('アップデートの状態を確認できませんでした（タイムアウト）', 'error');
        return;
      }
      setTimeout(pollServuiUpdate, 3000);
    })
    .catch(() => {
      if (!st || st.phase !== 'watching') return;
      setTimeout(pollServuiUpdate, 3000);
    });
}

async function shutdownSystem() {
  if (!confirm('PC（サーバー本体）をシャットダウンしますか？\nシャットダウン後はサーバーの電源が切れ、debian-UIにアクセスできなくなります。')) return;
  try {
    const resp = await fetch('/api/system/shutdown', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      showStatus('PCのシャットダウンを開始しました。サーバーの電源が切れます。', 'info');
    } else {
      showStatus(`PCシャットダウンに失敗しました: ${data.message || data.errors}`, 'error');
    }
  } catch (e) {
    showStatus('PCのシャットダウンコマンドを送信しました。サーバーがシャットダウン中です...', 'info');
  }
}


// --- Dashboard ---
async function loadDashboard() {
  try {
    const resp = await fetch('/api/system/info');
    if (!resp.ok) throw new Error('HTTP ' + resp.status);
    const data = await resp.json();
    if (!data || !data.cpu || !data.memory || !data.disk) throw new Error('invalid system info');

    // サイドバーのホスト名表示
    const hostEl = document.getElementById('sidebar-hostname');
    if (hostEl && data.hostname) hostEl.textContent = data.hostname;

    // CPU
    const cpuPct = data.cpu.percent;
    document.getElementById('cpu-usage').textContent = `${cpuPct}%`;
    const cpuBar = document.getElementById('cpu-bar');
    cpuBar.style.width = `${cpuPct}%`;
    cpuBar.className = `stat-bar-fill ${cpuPct > 80 ? 'danger' : cpuPct > 60 ? 'warn' : ''}`;
    
    // CPU Temperature
    const tempEl = document.getElementById('cpu-temp-detail');
    if (tempEl) {
      if (data.cpu.temp !== null && data.cpu.temp !== undefined) {
        const tempVal = data.cpu.temp;
        const tempClass = tempVal >= 80 ? 'text-danger' : tempVal >= 65 ? 'text-warn' : 'text-accent';
        tempEl.innerHTML = `CPU温度: <span class="${tempClass}">${tempVal}°C</span>`;
      } else {
        tempEl.textContent = 'CPU温度: --';
      }
    }

    // CPUの種類 (/proc/cpuinfo の model name)
    const cpuModelEl = document.getElementById('cpu-model');
    if (cpuModelEl) {
      cpuModelEl.textContent = `CPU: ${data.cpu.model || '--'}`;
    }

    document.getElementById('cpu-detail').textContent =
      `${data.cpu.count_physical}コア | Load: ${data.cpu.load_avg['1min']} / ${data.cpu.load_avg['5min']} / ${data.cpu.load_avg['15min']}`;

    // Memory
    const memPct = data.memory.percent;
    document.getElementById('mem-usage').textContent = `${memPct}%`;
    const memBar = document.getElementById('mem-bar');
    memBar.style.width = `${memPct}%`;
    memBar.className = `stat-bar-fill ${memPct > 80 ? 'danger' : memPct > 60 ? 'warn' : ''}`;
    const memUsedGB = (data.memory.used / 1073741824).toFixed(1);
    const memTotalGB = (data.memory.total / 1073741824).toFixed(1);
    document.getElementById('mem-detail').textContent = `${memUsedGB} GB / ${memTotalGB} GB`;
    const memTypeEl = document.getElementById('mem-type');
    if (memTypeEl) {
      memTypeEl.textContent = `メモリ: ${data.memory.type || '--'}`;
    }

    // Disk
    const diskPct = data.disk.percent;
    document.getElementById('disk-usage').textContent = `${diskPct}%`;
    const diskBar = document.getElementById('disk-bar');
    diskBar.style.width = `${diskPct}%`;
    diskBar.className = `stat-bar-fill ${diskPct > 80 ? 'danger' : diskPct > 60 ? 'warn' : ''}`;
    const diskUsedGB = (data.disk.used / 1073741824).toFixed(1);
    const diskTotalGB = (data.disk.total / 1073741824).toFixed(1);
    document.getElementById('disk-detail').textContent = `${diskUsedGB} GB / ${diskTotalGB} GB`;
    const diskTypeEl = document.getElementById('disk-type');
    if (diskTypeEl) {
      diskTypeEl.textContent = `ディスク: ${data.disk.type || '--'}`;
    }

    // System info
    const uptimeH = Math.floor(data.uptime_seconds / 3600);
    const uptimeM = Math.floor((data.uptime_seconds % 3600) / 60);
    document.getElementById('sys-info').textContent =
      `ホスト名: ${data.hostname}\n` +
      `OS: ${data.os}\n` +
      `カーネル: ${data.kernel}\n` +
      `稼働時間: ${uptimeH}h ${uptimeM}m\n` +
      `ネット送信: ${(data.network.bytes_sent / 1048576).toFixed(1)} MB\n` +
      `ネット受信: ${(data.network.bytes_recv / 1048576).toFixed(1)} MB`;

    // Processes
    const procResp = await fetch('/api/system/processes');
    const procs = await procResp.json();
    const procList = document.getElementById('proc-list');
    procList.innerHTML = procs.map(p => `
      <tr>
        <td>${p.pid}</td>
        <td>${escapeHtml(p.name)}</td>
        <td>${p.cpu.toFixed(1)}</td>
        <td>${p.memory.toFixed(1)}</td>
        <td>${escapeHtml(p.user)}</td>
      </tr>
    `).join('');

  } catch (e) {
    console.error('Dashboard load error:', e);
  }
}

// --- Ports ---
async function scanPorts() {
  const container = document.getElementById('ports-list-container');
  container.innerHTML = '<p class="muted">スキャン中...</p>';
  try {
    const resp = await fetch('/api/ports/listen');
    const text = await resp.text();
    let data;
    try {
      data = JSON.parse(text);
    } catch (e) {
      container.innerHTML = `<p class="muted">サーバーエラー (${resp.status}): ${escapeHtml(text.slice(0, 200))}</p>`;
      return;
    }
    window._allPorts = data.ports;
    window._portIps = data.ips || [];
    renderIps(window._portIps);
    renderPorts(data.ports || []);
    if (data.error) {
      showStatus(`検出時に問題が発生しました: ${data.error}`, 'error');
    } else if (!resp.ok || !Array.isArray(data.ports)) {
      document.getElementById('ports-list-container').innerHTML =
        `<p class="muted">応答が不正です (HTTP ${resp.status})。debian-UIの再起動が必要な可能性があります。</p>`;
    }
  } catch (e) {
    container.innerHTML = `<p class="muted">エラー: ${escapeHtml(e.message)}</p>`;
  }
}

function renderIps(ips) {
  if (!ips || !ips.length) return;
  const labels = { enp: 'LAN', tailscale: 'Tailscale' };
  const items = ips.map(ip => {
    const label = Object.keys(labels).find(k => ip.iface.startsWith(k));
    return `${label ? labels[label] : ip.iface}: ${ip.address}`;
  });
  document.getElementById('ports-status').innerHTML =
    `<span class="badge badge-active">IPアドレス</span> ${items.map(escapeHtml).join(' / ')}`;
}

function ifaceLabel(iface) {
  if (iface.startsWith('tailscale')) return 'Tailscale';
  if (iface.startsWith('enp') || iface.startsWith('eth') || iface.startsWith('ens')) return 'LAN';
  return iface;
}

function addressLabel(address) {
  const ip = window._portIps.find(i => i.address === address);
  if (ip) return ifaceLabel(ip.iface);
  if (address.startsWith('fd7a:115c:a1e0')) return 'Tailscale';
  return null;
}

function renderPorts(ports) {
  const tbody = ports.map(p => {
    const proc = p.processes.length
      ? `${p.processes.map(escapeHtml).join(', ')} <span class="muted">(PID ${p.pids.join(', ')})</span>`
      : '<span class="muted">-</span>';
    let access;
    const lan = p.lan_access || p.access;
    if (lan === 'lan') {
      access = '<span class="badge badge-active">✅ LANから可能</span>';
    } else if (lan === 'wan') {
      access = '<span class="badge badge-active" title="WireGuard は WAN からも到達可能">✅ LAN/WANから可能</span>';
    } else if (lan === 'tailnet') {
      access = '<span class="badge badge-other">🔒 Tailnet経由のみ</span>';
    } else if (lan === 'multicast') {
      access = '<span class="badge badge-other" title="224.0.0.251:5353 / 239.255.255.250:1900 宛のみ許可">⚠️ マルチキャストのみ</span>';
    } else if (lan === 'blocked') {
      access = '<span class="badge badge-inactive">🔒 LANから不可 (FW)</span>';
    } else if (lan === 'limited') {
      const label = addressLabel(p.address);
      access = label
        ? `<span class="badge badge-other" title="${escapeHtml(p.address)}">⚠️ ${escapeHtml(label)}経由のみ</span>`
        : `<span class="badge badge-other" title="${escapeHtml(p.address)}">⚠️ ${escapeHtml(p.address)} 経由のみ</span>`;
    } else {
      access = '<span class="badge badge-inactive">❌ ローカルのみ</span>';
    }
    return `
      <tr>
        <td>${p.port}<span class="muted">/${p.proto}</span></td>
        <td>${escapeHtml(p.address)}${p.scope ? `<span class="muted">%${escapeHtml(p.scope)}</span>` : ''}</td>
        <td>${proc}</td>
        <td>${access}</td>
      </tr>
    `;
  }).join('');
  document.getElementById('ports-list-container').innerHTML = `
    <table class="proc-table">
      <thead>
        <tr><th>ポート</th><th>バインドアドレス</th><th>プロセス</th><th>LANアクセス</th></tr>
      </thead>
      <tbody>${tbody || '<tr><td colspan="4" class="muted">リッスン中のサービスはありません。</td></tr>'}</tbody>
    </table>
  `;
}

// --- Services ---
async function loadServices() {
  try {
    const resp = await fetch('/api/services');
    const services = await resp.json();
    window._allServices = services;
    renderServices(services);
  } catch (e) {
    console.error('Services load error:', e);
  }
}

function renderServices(services) {
  const tbody = document.getElementById('service-list');
  tbody.innerHTML = services.map(s => {
    const badgeClass = s.active === 'active' ? 'badge-active' :
                       s.active === 'inactive' ? 'badge-inactive' : 'badge-other';
    return `
      <tr>
        <td>${escapeHtml(s.name.replace('.service', ''))}</td>
        <td><span class="badge ${badgeClass}">${escapeHtml(s.active)}</span></td>
        <td>${escapeHtml(s.sub)}</td>
        <td>
          <div class="btn-group">
            <button class="btn btn-sm btn-success" onclick="serviceAction('${escapeJs(s.name)}','start')" title="開始"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polygon points="5 3 19 12 5 21 5 3"/></svg></button>
            <button class="btn btn-sm btn-danger" onclick="serviceAction('${escapeJs(s.name)}','stop')" title="停止"><svg viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="6" width="12" height="12" rx="1"/></svg></button>
            <button class="btn btn-sm btn-primary" onclick="serviceAction('${escapeJs(s.name)}','restart')" title="再起動"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M23 4v6h-6"/><path d="M20.49 15a9 9 0 11-2.12-9.36L23 10"/></svg></button>
            <button class="btn btn-sm btn-secondary" onclick="serviceDetail('${escapeJs(s.name)}')" title="詳細"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="12" cy="12" r="10"/><line x1="12" y1="16" x2="12" y2="12"/><line x1="12" y1="8" x2="12.01" y2="8"/></svg></button>
          </div>
        </td>
      </tr>
    `;
  }).join('');
}

function filterServices() {
  const _sq = document.getElementById('service-search');
  const q = (_sq && _sq.value ? _sq.value : '').toLowerCase();
  if (!Array.isArray(window._allServices)) return;
  const filtered = window._allServices.filter(s =>
    String(s.name || '').toLowerCase().includes(q)
  );
  renderServices(filtered);
}

async function serviceAction(name, action) {
  try {
    const resp = await fetch(`/api/services/${encodeURIComponent(name)}/${action}`, { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      showStatus(`サービスを${action === 'start' ? '開始' : action === 'stop' ? '停止' : '再起動'}しました: ${name}`, 'success');
    } else {
      showStatus(`操作に失敗しました: ${data.stderr || data.stdout}`, 'error');
    }
    loadServices();
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

async function serviceDetail(name) {
  try {
    const resp = await fetch(`/api/services/${encodeURIComponent(name)}/status`);
    const data = await resp.json();
    document.getElementById('service-detail-name').textContent = data.name;
    document.getElementById('service-detail-output').textContent = data.status_output;
    document.getElementById('service-detail').style.display = 'block';
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

// --- Packages ---
function sanitizeAptError(err) {
  if (!err) return '';
  return err
    .replace(/^WARNING: apt does not have a stable CLI interface\..*\n?/gm, '')
    .trim();
}

async function checkUpdates() {
  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = '<span class="spinner"></span> アップデート確認中...';

  try {
    const resp = await fetch('/api/packages/updates');
    const data = await resp.json();

    if (data.count === 0) {
      status.className = 'status-msg show success';
      status.textContent = '全パッケージが最新です。';
      document.getElementById('btn-upgrade-all').style.display = 'none';
      document.getElementById('package-list-container').innerHTML =
        '<p class="muted">利用可能なアップデートはありません。</p>';
    } else {
      status.className = 'status-msg show info';
      status.textContent = `${data.count}個のパッケージがアップデート可能です。`;
      document.getElementById('btn-upgrade-all').style.display = 'inline-block';

      const container = document.getElementById('package-list-container');
      container.innerHTML = data.packages.map(p => `
        <div class="package-item">
          <span>${escapeHtml(p.name)}</span>
          <button class="btn btn-sm btn-primary" onclick="upgradePackage('${escapeJs(p.name)}')">更新</button>
        </div>
      `).join('');
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

async function upgradePackage(name) {
  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = `<span class="spinner"></span> ${name} を更新中...`;

  try {
    const resp = await fetch(`/api/packages/upgrade/${encodeURIComponent(name)}`, { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      status.className = 'status-msg show success';
      status.textContent = `${name} を更新しました。`;
      checkUpdates();
    } else {
      status.className = 'status-msg show error';
      const cleanErr = sanitizeAptError(data.errors);
      status.textContent = cleanErr ? `更新に失敗しました: ${cleanErr}` : '更新に失敗しました。';
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

async function upgradeAll() {
  if (!confirm('全パッケージを更新しますか？')) return;

  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = '<span class="spinner"></span> 全パッケージを更新中... (数分かかる場合があります)';

  try {
    const resp = await fetch('/api/packages/upgrade', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      status.className = 'status-msg show success';
      status.textContent = data.output ? `全パッケージの更新が完了しました。\n${data.output}` : '全パッケージの更新が完了しました。';
      checkUpdates();
    } else {
      status.className = 'status-msg show error';
      const cleanErr = sanitizeAptError(data.errors);
      status.textContent = cleanErr ? `更新に失敗しました: ${cleanErr}` : '更新に失敗しました。';
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

// アップデート ターミナル実行版: Cachy-UIの「Cachy-Update ターミナル」と同等。
// backendのupgradeAllと同フロー (apt update → dpkg修復 → 依存関係修復 → apt upgrade) を
// ターミナルで実行し、進捗をその場で確認できるようにする。
function upgradeTerminal() {
  if (!confirm('アップデートをターミナルで実行しますか？\n\nターミナル画面に移動し、リスト更新 → 依存関係の修復 → 全パッケージ更新の順に実行します。\n進捗はターミナルで確認できます。')) return;
  const cmd = "sudo apt-get update && sudo dpkg --configure -a && sudo DEBIAN_FRONTEND=noninteractive apt-get --fix-broken install -y -o Dpkg::Options::='--force-confdef' -o Dpkg::Options::='--force-confold' && sudo DEBIAN_FRONTEND=noninteractive apt-get upgrade -y -o Dpkg::Options::='--force-confdef' -o Dpkg::Options::='--force-confold'";
  sendToTerminal(cmd, 'アップデートをターミナルで実行します');
}

async function fixPackages() {
  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = '<span class="spinner"></span> パッケージの依存関係を修復中...';

  try {
    const resp = await fetch('/api/packages/fix', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      status.className = 'status-msg show success';
      status.textContent = 'パッケージの依存関係を修復しました。';
      checkUpdates();
    } else {
      status.className = 'status-msg show error';
      const cleanErr = sanitizeAptError(data.errors);
      status.textContent = cleanErr ? `修復に失敗しました: ${cleanErr}` : '修復に失敗しました。';
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

async function unlockPackageLocks() {
  if (!confirm('apt/dpkg のロックファイルを削除してロックを解除しますか？\n\n削除後に dpkg --configure -a を実行します。')) return;

  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = '<span class="spinner"></span> ロックを解除中...';

  try {
    const resp = await fetch('/api/packages/unlock', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      status.className = 'status-msg show success';
      status.textContent = 'ロックを解除しました。';
    } else {
      status.className = 'status-msg show error';
      const cleanErr = sanitizeAptError(data.errors);
      status.textContent = cleanErr ? `ロック解除に失敗しました: ${cleanErr}` : 'ロック解除に失敗しました。';
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

async function forceUpgradeAll() {
  if (!confirm('Phased Updates も含めて全パッケージを強制更新しますか？')) return;

  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = '<span class="spinner"></span> 全パッケージを強制更新中... (数分かかる場合があります)';

  try {
    const resp = await fetch('/api/packages/force-upgrade', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      status.className = 'status-msg show success';
      status.textContent = '全パッケージの強制更新が完了しました。';
      checkUpdates();
    } else {
      status.className = 'status-msg show error';
      const cleanErr = sanitizeAptError(data.errors);
      status.textContent = cleanErr ? `更新に失敗しました: ${cleanErr}` : '更新に失敗しました。';
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

async function autoremovePackages() {
  if (!confirm('不要なパッケージを削除しますか？')) return;

  const status = document.getElementById('package-status');
  status.className = 'status-msg show info';
  status.innerHTML = '<span class="spinner"></span> 不要なパッケージを削除中...';

  try {
    const resp = await fetch('/api/packages/autoremove', { method: 'POST' });
    const data = await resp.json();
    if (data.success) {
      status.className = 'status-msg show success';
      status.textContent = '不要なパッケージを削除しました。';
      checkUpdates();
    } else {
      status.className = 'status-msg show error';
      const cleanErr = sanitizeAptError(data.errors);
      status.textContent = cleanErr ? `削除に失敗しました: ${cleanErr}` : '削除に失敗しました。';
    }
  } catch (e) {
    status.className = 'status-msg show error';
    status.textContent = `エラー: ${e.message}`;
  }
}

// --- Terminal ---
// The shell lives on the server and is keyed by a random id kept in
// localStorage. Closing the browser only detaches this viewer; the command
// keeps running and reconnecting replays the recent output.
function makeTerminalSessionId() {
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
}

function getTerminalSessionId() {
  let id = null;
  try { id = localStorage.getItem(TERM_SESSION_KEY); } catch (e) {}
  if (!id || !TERM_SESSION_RE.test(id)) {
    id = makeTerminalSessionId();
    try { localStorage.setItem(TERM_SESSION_KEY, id); } catch (e) {}
  }
  return id;
}

function resetTerminalSessionId() {
  try { localStorage.removeItem(TERM_SESSION_KEY); } catch (e) {}
}

async function killTerminalSession(id) {
  if (!id || !TERM_SESSION_RE.test(id)) return;
  try {
    await fetch('/api/terminal/kill', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ session: id }),
    });
  } catch (e) {}
}

function setTerminalButtonState(connected) {
  const label = document.getElementById('terminal-connect-text');
  if (label) label.textContent = connected ? '切断' : '接続';
}

async function openTerminalAt(path) {
  if (!path) return;
  pendingTerminalCwd = path;
  const cwdLabel = document.getElementById('terminal-cwd-label');
  if (cwdLabel) cwdLabel.textContent = '';
  if (ws) {
    ws.onclose = null;
    ws.onerror = null;
    try { ws.close(); } catch (e) {}
    ws = null;
  }
  // A directory jump starts a fresh shell, so end the previous session.
  let oldId = null;
  try { oldId = localStorage.getItem(TERM_SESSION_KEY); } catch (e) {}
  if (oldId) await killTerminalSession(oldId);
  resetTerminalSessionId();
  switchTab('terminal');
}

async function restartTerminalSession() {
  if (!confirm('現在のターミナルセッションを終了して、新しいシェルを開始しますか？\n実行中の処理も停止します。')) {
    return;
  }
  const oldId = getTerminalSessionId();
  if (ws) {
    ws.onclose = null;
    ws.onerror = null;
    try { ws.close(); } catch (e) {}
    ws = null;
  }
  await killTerminalSession(oldId);
  resetTerminalSessionId();
  pendingTerminalCwd = null;
  connectTerminal();
}

async function endTerminalSession() {
  if (!confirm('現在のターミナルセッションを終了しますか？\n実行中の処理も停止します。')) {
    return;
  }
  const oldId = getTerminalSessionId();
  if (ws) {
    // 終了通知を表示しないようハンドラを外してから切断する
    ws.onclose = null;
    ws.onerror = null;
    ws.onmessage = null;
    try { ws.close(); } catch (e) {}
    ws = null;
  }
  await killTerminalSession(oldId);
  resetTerminalSessionId();
  pendingTerminalCwd = null;
  terminalExitNotified = true;
  setTerminalButtonState(false);
  const cwdLabel = document.getElementById('terminal-cwd-label');
  if (cwdLabel) cwdLabel.textContent = '';
  if (term) {
    term.clear();
    term.writeln('\r\n\x1b[33mセッションを終了しました。「接続」で新しいセッションを開始できます。\x1b[0m');
  }
}

function clearTerminal() {
  if (!term) return;
  term.clear();
  term.focus();
}

function connectTerminal() {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    ws.close();
    return;
  }

  const container = document.getElementById('terminal-container');
  container.innerHTML = '';

  if (term) {
    term.dispose();
  }

  terminalExitNotified = false;

  term = new Terminal({
    cursorBlink: true,
    fontSize: 14,
    fontFamily: '"Fira Code", "SF Mono", Menlo, monospace',
    theme: {
      background: '#1a1b26',
      foreground: '#c0caf5',
      cursor: '#c0caf5',
      selectionBackground: '#33467c',
      black: '#15161e',
      red: '#f7768e',
      green: '#9ece6a',
      yellow: '#e0af68',
      blue: '#7aa2f7',
      magenta: '#bb9af7',
      cyan: '#7dcfff',
      white: '#a9b1d6',
    },
  });

  fitAddon = new FitAddon.FitAddon();
  term.loadAddon(fitAddon);
  term.open(container);
  setTimeout(() => fitAddon.fit(), 50);

  const protocol = location.protocol === 'https:' ? 'wss' : 'ws';
  const params = new URLSearchParams({ session: getTerminalSessionId() });
  if (pendingTerminalCwd) params.set('cwd', pendingTerminalCwd);
  const cwdLabel = document.getElementById('terminal-cwd-label');
  if (cwdLabel) {
    cwdLabel.textContent = pendingTerminalCwd ? `— ${pendingTerminalCwd} で開いています` : '';
  }
  pendingTerminalCwd = null;
  ws = new WebSocket(`${protocol}://${location.host}/ws/terminal?${params.toString()}`);

  ws.onopen = () => {
    setTerminalButtonState(true);
    term.writeln('\x1b[36m接続中...\x1b[0m\r\n');
    ws.send(JSON.stringify({
      type: 'resize',
      cols: term.cols,
      rows: term.rows,
    }));
  };

  ws.onmessage = (event) => {
    let msg = null;
    try { msg = JSON.parse(event.data); } catch (e) {}
    if (!msg || typeof msg !== 'object') {
      // Backward-compatible fallback for raw terminal output.
      term.write(event.data);
      return;
    }
    if (msg.type === 'session') {
      if (msg.resumed) {
        term.writeln('\x1b[36m前回のセッションに再接続しました（バックグラウンドで継続中）\x1b[0m\r\n');
      } else {
        term.writeln('\x1b[36m新しいセッションを開始しました。ブラウザを閉じても処理は継続します。\x1b[0m\r\n');
      }
    } else if (msg.type === 'output') {
      term.write(msg.data || '');
    } else if (msg.type === 'exit') {
      terminalExitNotified = true;
      term.writeln('\r\n\x1b[33mシェルが終了しました。次回接続時に新しいセッションを開始します。\x1b[0m');
    }
  };

  ws.onclose = () => {
    setTerminalButtonState(false);
    if (!terminalExitNotified) {
      term.writeln('\r\n\x1b[33m切断しました。シェルはサーバー上で継続しています。「接続」で再開できます。\x1b[0m');
    }
  };

  ws.onerror = (e) => {
    term.writeln('\r\n\x1b[31m接続エラー\x1b[0m');
  };

  term.onData(data => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'input', data }));
    }
  });

  term.onResize(({ cols, rows }) => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'resize', cols, rows }));
    }
  });

  if (!window._debianuiTermResizeBound) {
    window._debianuiTermResizeBound = true;
    window.addEventListener('resize', () => {
      if (fitAddon) { try { fitAddon.fit(); } catch (e) {} }
    });
  }
}

// --- Wi-Fi ---
async function loadWifiStatus() {
  const statusMsg = document.getElementById('wifi-status-msg');
  const currentCard = document.getElementById('wifi-current-card');

  try {
    const resp = await fetch('/api/wifi/status');
    const data = await resp.json();
    wifiStatusData = data;

    const toggleText = document.getElementById('wifi-toggle-text');
    if (toggleText) {
      toggleText.textContent = data.enabled ? 'Wi-FiをOFFにする' : 'Wi-FiをONにする';
    }

    if (!data.available) {
      statusMsg.className = 'status-msg show info';
      statusMsg.textContent = data.message || '利用可能なWi-Fiインターフェースが見つかりません。Wi-Fiアダプターが接続されているか確認してください。';
      currentCard.style.display = 'none';
      document.getElementById('wifi-networks-container').innerHTML =
        '<p class="muted">Wi-Fiインターフェースが無効または接続されていません。</p>';
      return;
    }

    if (!data.enabled) {
      statusMsg.className = 'status-msg show info';
      statusMsg.textContent = 'Wi-Fi機能が無効化されています。「Wi-FiをONにする」ボタンをクリックして有効化してください。';
      currentCard.style.display = 'none';
      return;
    }

    statusMsg.className = 'status-msg';

    if (data.connected && data.current) {
      currentCard.style.display = 'block';
      document.getElementById('wifi-current-ssid').textContent = data.current.ssid;
      const sig = data.current.signal ? `信号強度: ${data.current.signal}% | ` : '';
      const ip = data.current.ip ? `IP: ${data.current.ip} | ` : '';
      const dev = data.current.device ? `デバイス: ${data.current.device}` : '';
      document.getElementById('wifi-current-detail').textContent = `${sig}${ip}${dev}`;
    } else {
      currentCard.style.display = 'none';
    }

    // Auto-scan on load
    scanWifi();

  } catch (e) {
    statusMsg.className = 'status-msg show error';
    statusMsg.textContent = `Wi-Fiステータス取得エラー: ${e.message}`;
  }
}

async function scanWifi() {
  const container = document.getElementById('wifi-networks-container');
  const statusMsg = document.getElementById('wifi-status-msg');
  container.innerHTML = '<p class="muted"><span class="spinner"></span> 周囲のWi-Fiネットワークをスキャン中...</p>';

  try {
    const resp = await fetch('/api/wifi/scan');
    const data = await resp.json();

    if (!data.success) {
      container.innerHTML = `<p class="muted text-danger">${escapeHtml(data.error || 'スキャンに失敗しました。')}</p>`;
      return;
    }

    if (!data.networks || data.networks.length === 0) {
      container.innerHTML = '<p class="muted">検出されたWi-Fiネットワークはありません。「Wi-Fiスキャン」をクリックして再試行してください。</p>';
      return;
    }

    container.innerHTML = `
      <table class="proc-table">
        <thead>
          <tr>
            <th>SSID</th>
            <th>電波強度</th>
            <th>セキュリティ</th>
            <th>周波数 / Ch</th>
            <th>状態</th>
            <th>操作</th>
          </tr>
        </thead>
        <tbody>
          ${data.networks.map(net => {
            const isConnected = net.in_use;
            const isOpen = !net.security || net.security.toLowerCase() === 'open' || net.security.includes('--');
            const safeSSID = escapeHtml(net.ssid);
            const jsSSID = escapeJs(net.ssid);
            const safeBSSID = escapeHtml(net.bssid || '');
            const safeSec = escapeHtml(net.security);
            const jsSec = escapeJs(net.security);
            const jsBSSID = escapeJs(net.bssid || '');
            const freqStr = net.freq ? `${net.freq} (${net.chan || '-'})` : (net.chan || '-');

            let sigClass = 'signal-good';
            if (net.signal < 40) sigClass = 'signal-weak';
            else if (net.signal < 70) sigClass = 'signal-medium';

            return `
              <tr>
                <td>
                  <div class="wifi-ssid-cell">
                    ${isOpen ? '' : '<svg class="icon-lock" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><rect x="3" y="11" width="18" height="11" rx="2" ry="2"/><path d="M7 11V7a5 5 0 0 1 10 0v4"/></svg>'}
                    <span style="font-weight:600;">${safeSSID}</span>
                  </div>
                </td>
                <td>
                  <div class="wifi-signal-wrap">
                    <span class="wifi-signal-bar ${sigClass}" style="width:${Math.max(10, net.signal)}%;"></span>
                    <span>${net.signal}%</span>
                  </div>
                </td>
                <td><span class="badge badge-other">${safeSec}</span></td>
                <td>${escapeHtml(freqStr)}</td>
                <td>
                  ${isConnected ? '<span class="badge badge-active">接続中</span>' : '<span class="badge badge-other">未接続</span>'}
                </td>
                <td>
                  ${isConnected ? `
                    <button class="btn btn-sm btn-danger" onclick="disconnectWifi('${jsSSID}')">切断</button>
                  ` : `
                    <button class="btn btn-sm btn-primary" onclick="openWifiConnect('${jsSSID}', '${jsSec}', '${jsBSSID}')">接続</button>
                  `}
                </td>
              </tr>
            `;
          }).join('')}
        </tbody>
      </table>
    `;

  } catch (e) {
    container.innerHTML = `<p class="muted text-danger">スキャンエラー: ${escapeHtml(e.message)}</p>`;
  }
}

function openWifiConnect(ssid, security, bssid) {
  selectedWifiNetwork = { ssid, security, bssid };
  document.getElementById('wifi-modal-title').textContent = `「${ssid}」に接続`;
  document.getElementById('wifi-modal-subtitle').textContent = `セキュリティ: ${security || 'Open'}`;
  
  const pwdInput = document.getElementById('wifi-password');
  pwdInput.value = '';
  document.getElementById('wifi-modal-status').className = 'status-msg';

  const isOpen = !security || security.toLowerCase() === 'open' || security.includes('--');
  const pwdGroup = document.getElementById('wifi-pwd-group');
  if (isOpen) {
    pwdGroup.style.display = 'none';
  } else {
    pwdGroup.style.display = 'block';
    setTimeout(() => pwdInput.focus(), 100);
  }

  document.getElementById('wifi-modal').style.display = 'flex';
}

function closeWifiModal() {
  document.getElementById('wifi-modal').style.display = 'none';
  selectedWifiNetwork = null;
}

function togglePwdVisibility() {
  const pwdInput = document.getElementById('wifi-password');
  pwdInput.type = pwdInput.type === 'password' ? 'text' : 'password';
}

async function submitWifiConnect() {
  if (!selectedWifiNetwork) return;

  const password = document.getElementById('wifi-password').value;
  const statusEl = document.getElementById('wifi-modal-status');
  const submitBtn = document.getElementById('btn-wifi-connect-submit');

  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> 接続中... (十数秒かかる場合があります)';
  submitBtn.disabled = true;

  try {
    const resp = await fetch('/api/wifi/connect', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        ssid: selectedWifiNetwork.ssid,
        password: password,
        bssid: selectedWifiNetwork.bssid,
      }),
    });

    const data = await resp.json();
    submitBtn.disabled = false;

    if (data.success) {
      statusEl.className = 'status-msg show success';
      statusEl.textContent = '接続に成功しました！';
      showStatus(`Wi-Fi「${selectedWifiNetwork.ssid}」に接続しました`, 'success');
      setTimeout(() => {
        closeWifiModal();
        loadWifiStatus();
      }, 1200);
    } else {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `接続エラー: ${data.message || '接続できませんでした'}`;
    }
  } catch (e) {
    submitBtn.disabled = false;
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  }
}

async function disconnectWifi(ssid) {
  if (!confirm(`Wi-Fi接続を切断しますか？`)) return;

  try {
    const resp = await fetch('/api/wifi/disconnect', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ssid: ssid || (wifiStatusData?.current?.ssid || '') }),
    });
    const data = await resp.json();
    if (data.success) {
      showStatus('Wi-Fiを切断しました', 'success');
      loadWifiStatus();
    } else {
      showStatus(`切断に失敗しました: ${data.message}`, 'error');
    }
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

async function forgetWifi() {
  const ssid = wifiStatusData?.current?.ssid;
  if (!ssid) return;
  if (!confirm(`「${ssid}」の接続設定を削除しますか？`)) return;

  try {
    const resp = await fetch('/api/wifi/forget', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ ssid }),
    });
    const data = await resp.json();
    if (data.success) {
      showStatus(`「${ssid}」の設定を削除しました`, 'success');
      loadWifiStatus();
    } else {
      showStatus(`削除に失敗しました: ${data.message}`, 'error');
    }
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

async function toggleWifi() {
  if (!wifiStatusData) return;
  const targetState = !wifiStatusData.enabled;
  try {
    const resp = await fetch('/api/wifi/toggle', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enable: targetState }),
    });
    const data = await resp.json();
    if (data.success) {
      showStatus(`Wi-Fiを${targetState ? '有効化' : '無効化'}しました`, 'success');
      setTimeout(loadWifiStatus, 1000);
    } else {
      showStatus(`操作に失敗しました: ${data.message}`, 'error');
    }
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

// --- Disks (表示専用: Disk Manager「パーティション操作」と同構成。操作は Disk Manager で行う) ---
const DISK_FS_COLORS = {
  ext4: '#16a34a', btrfs: '#0e7490', xfs: '#65a30d', ntfs: '#2563eb',
  vfat: '#eab308', exfat: '#f97316', fat32: '#eab308', fat16: '#eab308',
  swap: '#a855f7', '': '#64748b'
};

function diskFsColor(fstype) {
  fstype = (fstype || '').toLowerCase();
  return DISK_FS_COLORS[fstype] || '#0891b2';
}

function diskSegTitle(p) {
  return p.path + ' ' + p.size + (p.fstype ? ' [' + p.fstype + ']' : '') +
    (p.used ? ' 使用中' + p.used : '') + (p.mountpoint ? ' mounted:' + p.mountpoint : '');
}

async function loadDisks() {
  const container = document.getElementById('disks-container');
  const statusMsg = document.getElementById('disk-status-msg');
  container.innerHTML = '<p class="muted"><span class="spinner"></span> ディスク情報を取得中...</p>';
  statusMsg.className = 'status-msg';

  try {
    const resp = await fetch('/api/disks/info');
    const data = await resp.json();
    const devices = data.devices || [];

    if (devices.length === 0) {
      statusMsg.className = 'status-msg show info';
      statusMsg.textContent = 'ディスクデバイスが検出されませんでした。';
      container.innerHTML = '';
      document.getElementById('disk-legend').innerHTML = '';
      return;
    }

    buildDiskLegend(devices);
    container.innerHTML = devices.map(renderDiskInfo).join('');

  } catch (e) {
    statusMsg.className = 'status-msg show error';
    statusMsg.textContent = `ディスク情報取得エラー: ${e.message}`;
    container.innerHTML = '';
  }
}

function buildDiskLegend(devices) {
  const seen = {};
  devices.forEach(d => (d.partitions || []).forEach(p => { seen[(p.fstype || '').toLowerCase()] = true; }));
  const items = Object.keys(seen).map(f =>
    '<span><span class="disk-sw" style="background:' + diskFsColor(f) + '"></span>' + escapeHtml(f || '不明') + '</span>').join('') +
    '<span><span class="disk-sw disk-sw-free"></span>空き領域</span>' +
    '<span class="muted">■ 内側の暗い部分は使用中容量（参考値）</span>';
  document.getElementById('disk-legend').innerHTML = items;
}

function renderDiskInfo(d) {
  const sysBadge = d.is_system ? '<span class="disk-sys-badge">システム</span>' : '';
  const tableLabel = d.needs_init ? 'なし（未初期化）' : (d.table || '不明');
  const head = '<div class="disk-dev-path">' + escapeHtml(d.path) + ' — ' + escapeHtml(d.size) + ' [' + escapeHtml(tableLabel) + ']' + sysBadge + '</div>' +
    '<div class="disk-dev-meta">モデル: ' + escapeHtml(d.model || '-') + ' / シリアル: <span class="disk-serial">' + escapeHtml(d.serial || '-') + '</span> / 接続: ' + escapeHtml(d.tran || '不明') + '</div>';

  if (d.needs_init && !d.is_system) {
    const bar = '<div class="disk-pbar"><div class="disk-seg disk-free" style="width:100%" title="未初期化領域 ' + escapeHtml(d.size) + '">' +
      '<div class="disk-seg-label">未初期化 ' + escapeHtml(d.size) + '</div></div></div>';
    const rows = '<tr><td>未初期化領域</td><td>' + escapeHtml(d.size) + '</td><td>-</td><td>-</td><td>-</td><td>-</td></tr>';
    return '<div class="disk-dev">' + head +
      '<div class="muted" style="margin-top:8px">パーティションテーブルがありません。初期化・作成は Disk Manager で行ってください。</div>' +
      bar +
      '<table class="disk-part-table"><tr><th>パーティション</th><th>容量</th><th>FS</th><th>使用率</th><th>ラベル</th><th>マウント</th></tr>' + rows + '</table></div>';
  }

  const total = d.size_bytes || 1;
  const items = [];
  (d.partitions || []).forEach(p => items.push({ kind: 'part', start: p.start_bytes || 0, bytes: p.size_bytes || 0, p: p }));
  (d.free_spaces || []).forEach(f => items.push({ kind: 'free', start: f.start_bytes || 0, bytes: f.size_bytes || 0, f: f }));
  items.sort((a, b) => a.start - b.start);

  let bar = '<div class="disk-pbar">';
  items.forEach(it => {
    const pct = Math.max(0.6, it.bytes / total * 100);
    if (it.kind === 'part') {
      const p = it.p;
      let usePct = 0;
      if (p.used_bytes && p.size_bytes) usePct = Math.min(100, p.used_bytes / p.size_bytes * 100);
      const short = p.path.replace(d.path, '').replace('/dev/', '') || p.path;
      bar += '<div class="disk-seg" style="width:' + pct + '%;background:' + diskFsColor(p.fstype) + '" title="' + escapeHtml(diskSegTitle(p)) + '">' +
        (usePct ? '<div class="disk-used" style="width:' + usePct + '%"></div>' : '') +
        '<div class="disk-seg-label">' + escapeHtml(short) + '</div></div>';
    } else {
      const f = it.f;
      bar += '<div class="disk-seg disk-free" style="width:' + pct + '%" title="空き領域 ' + escapeHtml(f.size) + '">' +
        '<div class="disk-seg-label">空き ' + escapeHtml(f.size) + '</div></div>';
    }
  });
  bar += '</div>';

  const rows = (d.partitions || []).map(p => {
    let usePct = 0, useTxt = '-';
    if (p.used_bytes && p.size_bytes) {
      usePct = Math.min(100, p.used_bytes / p.size_bytes * 100);
      useTxt = p.use_percent || (usePct.toFixed(0) + '%');
    } else if (p.size_bytes) {
      useTxt = p.use_percent || '-';
    }
    const ubar = '<div class="disk-ubar"><div style="width:' + usePct + '%"></div></div>';
    return '<tr>' +
      '<td>' + escapeHtml(p.path) + '</td><td>' + escapeHtml(p.size) + '</td><td>' + escapeHtml(p.fstype || '-') + '</td>' +
      '<td>' + escapeHtml(useTxt) + '<br>' + ubar + '</td>' +
      '<td>' + escapeHtml(p.label || p.partlabel || '-') + '</td><td>' + escapeHtml(p.mountpoint || '-') + '</td></tr>';
  }).join('') + (d.free_spaces || []).map(f =>
    '<tr><td>空き領域</td><td>' + escapeHtml(f.size) + '</td><td>-</td><td>-</td><td>-</td><td>-</td></tr>'
  ).join('');

  return '<div class="disk-dev">' + head + bar +
    '<table class="disk-part-table"><tr><th>パーティション</th><th>容量</th><th>FS</th><th>使用率</th><th>ラベル</th><th>マウント</th></tr>' +
    (rows || '<tr><td colspan="6">パーティション情報がありません</td></tr>') + '</table></div>';
}

// --- GRUB ---
let grubPartitions = [];
let grubIsoResult = null;

// --- /iso 状態 (GRUB編集タブ / debian-resize 連携) ---
let isoStatusData = null;

async function loadIsoStatus() {
  const el = document.getElementById('iso-status-container');
  if (!el) return;
  try {
    const resp = await fetch('/api/iso/status');
    const d = await resp.json();
    isoStatusData = d;
    const lines = [];
    if (d.iso_mounted) {
      const df = d.iso_df || {};
      const dfText = df.size ? ` (使用 ${escapeHtml(df.used || '-')} / ${escapeHtml(df.size)}${df.avail ? ', 空き ' + escapeHtml(df.avail) : ''})` : '';
      lines.push(`<span class="text-success">/iso マウント済み:</span> <code>${escapeHtml(d.iso_info || d.iso_device)}</code>${dfText}`);
    } else {
      lines.push(`<span class="text-warn">/iso 未マウント。</span> <span class="muted">fstab 登録: ${d.iso_in_fstab ? 'あり' : 'なし'} / ルート: ${escapeHtml(d.root_fstype || '-')} ${d.disk_pttype ? '(' + escapeHtml(d.disk_pttype) + ')' : ''} / ルートは最後尾パーティション: ${d.root_is_last_partition === true ? 'はい' : (d.root_is_last_partition === false ? 'いいえ' : '不明')}</span>`);
    }
    if (d.reserve_job_pending) {
      lines.push(`<span class="text-warn">/iso パーティション作成が予約済みです (再起動待ち)。再起動すると initramfs が縮小と作成を実行します。</span>`);
    }
    if (d.iso_files && d.iso_files.length) {
      const kindLabel = { clonezilla: 'Clonezilla', debian: 'Debian', ubuntu: 'Ubuntu', iso: 'ISO' };
      const items = d.iso_files.map(f =>
        `<code>${escapeHtml(f.name)}</code> (${escapeHtml(f.size)}, ${escapeHtml(f.mtime)}) [${kindLabel[f.kind] || 'ISO'}]`
      ).join('<br>');
      lines.push(`<span style="font-weight:600;">/iso 内のISO:</span><br>${items}`);
    } else if (d.iso_mounted) {
      lines.push(`<span class="muted">/iso 内に ISO ファイルは見つかりません。</span>`);
    }
    const cz = d.clonezilla_isos && d.clonezilla_isos.length
      ? `検出済み (${escapeHtml(d.clonezilla_isos[0].name)}${d.clonezilla_isos.length > 1 ? ' 他 ' + (d.clonezilla_isos.length - 1) + ' 件' : ''})`
      : 'ISO なし';
    lines.push(`<span style="font-weight:600;">Clonezilla:</span> ${escapeHtml(cz)} / 自動バックアップ用エントリ: ${d.backup_entry_registered ? '登録済み' : '未登録'} / GRUB_DEFAULT: <code>${escapeHtml(d.grub_default || '-')}</code>`);
    el.innerHTML = lines.map(l => `<div style="margin-bottom:0.3rem;">${l}</div>`).join('');

    const reserveBtn = document.getElementById('btn-iso-reserve');
    const reserveDryBtn = document.getElementById('btn-iso-reserve-dry');
    const cancelBtn = document.getElementById('btn-iso-cancel');
    const bundledOk = d.bundled && d.bundled.reserve;
    if (reserveBtn) reserveBtn.disabled = !bundledOk || d.iso_mounted || d.reserve_job_pending;
    if (reserveDryBtn) reserveDryBtn.disabled = !bundledOk || d.iso_mounted || d.reserve_job_pending;
    if (cancelBtn) cancelBtn.disabled = !bundledOk || !d.reserve_job_pending;
  } catch (e) {
    el.innerHTML = `<span class="muted">/iso 状態取得エラー: ${escapeHtml(e.message)}</span>`;
  }
}

function sendIsoToolCommand(kind) {
  const base = '$HOME/workspace/debianui/debianui-main/iso-tools';
  const statusEl = document.getElementById('iso-status-msg');
  const showErr = (msg) => {
    if (statusEl) { statusEl.className = 'status-msg show error'; statusEl.textContent = msg; }
    showStatus(msg, 'error');
  };
  const askSize = () => {
    const size = window.prompt('ISO パーティションのサイズを指定してください (例: 10G / 20G / 512M、2GiB以上)', '10G');
    if (size === null) return null;
    const clean = String(size).trim();
    if (!/^[0-9]+[GM]$/i.test(clean)) {
      showErr('サイズの形式が不正です (例: 10G)');
      return null;
    }
    return clean.toUpperCase();
  };
  const dropSwapEl = document.getElementById('iso-drop-swapfile');
  const dropSwap = (kind === 'reserve' || kind === 'reserve-dry') && dropSwapEl && dropSwapEl.checked
    ? ' --drop-swapfile' : '';
  const keepSwapPartEl = document.getElementById('iso-keep-swap-partition');
  const replaceSwapPartEl = document.getElementById('iso-replace-swap-partition');
  const recreateSwapPartEl = document.getElementById('iso-recreate-swap-partition');
  const keepSwapPart = (kind === 'reserve' || kind === 'reserve-dry') && keepSwapPartEl && keepSwapPartEl.checked
    ? ' --keep-swap-partition' : '';
  const recreateSwapPart = !keepSwapPart && (kind === 'reserve' || kind === 'reserve-dry') && recreateSwapPartEl && recreateSwapPartEl.checked
    ? ' --recreate-swap-partition' : '';
  const replaceSwapPart = !keepSwapPart && !recreateSwapPart && (kind === 'reserve' || kind === 'reserve-dry') && replaceSwapPartEl && replaceSwapPartEl.checked
    ? ' --replace-swap-partition' : '';
  let cmd = null;
  if (kind === 'reserve-dry') {
    const size = askSize();
    if (!size) return;
    cmd = `sudo bash "${base}/debian-resize/reserve.sh" --dry-run${dropSwap}${keepSwapPart}${replaceSwapPart}${recreateSwapPart} ${size}`;
  } else if (kind === 'reserve') {
    const size = askSize();
    if (!size) return;
    const swapNote = (dropSwap
      ? '\n・swapファイルも削除します (fstab も修正されます。ターミナルで確認プロンプトが出ます)' : '')
      + (replaceSwapPart
        ? '\n・末尾のswapパーティションも削除します (再起動後に同じ容量の /swapfile が作成されます)' : '')
      + (recreateSwapPart
        ? '\n・末尾のswapパーティションを削除し、ISOパーティションの後ろに同じ容量・同じUUIDで作り直します' : '')
      + (keepSwapPart
        ? '\n・末尾のswapパーティションは残したまま、ルートとswapの間にISOパーティションを作ります (再起動完了まで休止状態は使わないでください)' : '');
    if (!confirm(`ISO パーティション (${size}) の作成を予約しますか？\n\n・事前に「計画を確認」(--dry-run) とディスクのバックアップを推奨します\n・予約後、再起動時に initramfs がルート(ext4)を縮小して /iso パーティションを作成します\n・途中で電源を切らないでください${swapNote}\n\nターミナルで内容を確認し、プロンプトに yes と入力してください`)) return;
    cmd = `sudo bash "${base}/debian-resize/reserve.sh"${dropSwap}${keepSwapPart}${replaceSwapPart}${recreateSwapPart} ${size}`;
  } else if (kind === 'cancel') {
    if (!confirm('ISO パーティション作成の予約を取り消しますか？\n\n再起動前にのみ有効です (縮小はまだ実行されていません)。')) return;
    cmd = `sudo bash "${base}/debian-resize/reserve.sh" --cancel`;
  } else {
    return;
  }
  sendToTerminal(cmd, '/iso ツール実行コマンドをターミナルに送信しました。進捗はターミナルで確認できます。');
}

async function loadGrub() {
  const statusMsg = document.getElementById('grub-status-msg');
  try {
    const resp = await fetch('/api/grub/info');
    const data = await resp.json();
    renderGrubInfo(data);
  } catch (e) {
    statusMsg.className = 'status-msg show error';
    statusMsg.textContent = `GRUB情報取得エラー: ${e.message}`;
  }
  loadGrubPartitions();
  loadIsoStatus();
  syncIsoDownloadStatus();
  loadDebianVersions();
}

function renderGrubInfo(data) {
  // Next-boot menu button state
  const nextBtn = document.getElementById('btn-grub-next-menu');
  if (nextBtn) {
    if (data.next_menu_armed) {
      nextBtn.classList.remove('btn-primary');
      nextBtn.classList.add('btn-success');
      nextBtn.textContent = '設定済み（次回起動時のみメニュー表示）';
    } else {
      nextBtn.classList.add('btn-primary');
      nextBtn.classList.remove('btn-success');
      nextBtn.textContent = '次回PC起動時にGRUBメニューを表示';
    }
  }

  // Current settings
  const s = data.settings || {};
  const rfBadge = s.recordfail === '1'
    ? '<span class="badge badge-warn">1（残存）</span>'
    : '<span class="badge badge-active">なし</span>';
  document.getElementById('grub-settings-container').innerHTML = `
    <table class="proc-table" style="max-width:620px;">
      <tbody>
        <tr><td style="width:40%;color:var(--text-muted);">設定ファイル</td><td>${escapeHtml(data.cfg_path || '見つかりません')}</td></tr>
        <tr><td style="color:var(--text-muted);">GRUB_DEFAULT</td><td><b>${escapeHtml(s.default ?? '未設定')}</b></td></tr>
        <tr><td style="color:var(--text-muted);">GRUB_TIMEOUT</td><td><b>${escapeHtml(s.timeout ?? '未設定')}</b> 秒
          <select id="grub-timeout-select" style="margin-left:0.75rem;padding:0.25rem 0.4rem;background:var(--bg-base);border:1px solid var(--border);border-radius:var(--radius-sm);color:var(--text-primary);">
            ${grubTimeoutOptions(s.timeout)}
          </select>
          <button class="btn btn-sm btn-primary" id="btn-grub-timeout" onclick="changeGrubTimeout()">変更</button>
        </td></tr>
        <tr><td style="color:var(--text-muted);">saved_entry</td><td>${escapeHtml(s.saved_entry || '（なし）')}</td></tr>
        <tr><td style="color:var(--text-muted);">next_entry</td><td>${escapeHtml(s.next_entry || '（なし）')}</td></tr>
        <tr><td style="color:var(--text-muted);">recordfail</td><td>${rfBadge}</td></tr>
      </tbody>
    </table>`;

  // Entry list
  const typeLabel = { toplevel: 'エントリー', submenu_header: 'サブメニュー', sub_entry: '└ 子エントリ' };
  const rows = (data.entries || []).map((e, i) => {
    const indent = e.class === 'sub_entry' ? '&nbsp;&nbsp;&nbsp;&nbsp;' : '';
    const srcBadge = e.source === 'custom'
      ? '<span class="badge badge-active">custom</span>'
      : '<span class="badge badge-other">auto</span>';
    const delBtn = (e.source === 'custom' && e.class !== 'submenu_header')
      ? `<button class="btn btn-sm btn-danger" onclick="deleteGrubEntry(${i}, '${escapeJs(e.name)}')" title="40_customから削除">削除</button>`
      : '';
    return `<tr>
      <td>${i}</td>
      <td>${escapeHtml(e.grub_id)}</td>
      <td>${typeLabel[e.class] || escapeHtml(e.class)}</td>
      <td>${srcBadge}</td>
      <td>${indent}${escapeHtml(e.name)}</td>
      <td>${delBtn}</td>
    </tr>`;
  }).join('');
  document.getElementById('grub-entries-container').innerHTML =
    (!data.entries || data.entries.length === 0)
      ? '<p class="muted">menuentryが見つかりませんでした。</p>'
      : `<table class="proc-table">
          <thead><tr><th>No.</th><th>GRUB ID</th><th>種別</th><th>出所</th><th>エントリー名</th><th>操作</th></tr></thead>
          <tbody>${rows}</tbody>
        </table>`;

  // Stale backups in /etc/grub.d
  const staleEl = document.getElementById('grub-stale-backups');
  if (data.stale_backups && data.stale_backups.length > 0) {
    staleEl.style.display = 'block';
    staleEl.innerHTML = '/etc/grub.d/に古いバックアップがあります（削除したエントリーが復活する原因）:<br>' +
      data.stale_backups.map(b => escapeHtml(b)).join('<br>') +
      ' <button class="btn btn-sm btn-danger" onclick="cleanupGrubBackups()" style="margin-top:0.4rem;">古いバックアップを削除</button>';
  } else {
    staleEl.style.display = 'none';
  }

  // EFI entries
  const efiEl = document.getElementById('grub-efi-container');
  if (!data.efi || data.efi.length === 0) {
    efiEl.innerHTML = '<p class="muted">efibootmgrが利用できないか、EFIブートエントリーがありません。</p>';
  } else {
    efiEl.innerHTML = `<table class="proc-table" style="max-width:760px;"><tbody>` +
      data.efi.map(e =>
        `<tr><td>${e.active ? '<span class="text-success">●</span>' : '<span class="muted">○</span>'} ${escapeHtml(e.text)}</td></tr>`
      ).join('') +
      '</tbody></table>';
  }
}

async function loadGrubPartitions() {
  try {
    const resp = await fetch('/api/grub/partitions');
    const data = await resp.json();
    grubPartitions = data.partitions || [];
    const sel = document.getElementById('grub-part-select');
    if (grubPartitions.length === 0) {
      sel.innerHTML = '<option value="">対象のパーティションがありません</option>';
      return;
    }
    sel.innerHTML = grubPartitions.map((p, i) => {
      const warn = p.supported ? '' : ' ⚠';
      const mp = p.mountpoint ? ` / ${p.mountpoint}` : '';
      return `<option value="${i}">${escapeHtml(p.name)} (${escapeHtml(p.size)}, ${escapeHtml(p.fstype || '不明')}${escapeHtml(mp)})${warn}</option>`;
    }).join('');
  } catch (e) {
    console.error('GRUB partitions load error:', e);
  }
}

function selectedGrubPartition() {
  const sel = document.getElementById('grub-part-select');
  return grubPartitions[parseInt(sel.value)] || null;
}

async function scanGrubIsos() {
  const p = selectedGrubPartition();
  const listEl = document.getElementById('grub-iso-list');
  const statusEl = document.getElementById('grub-add-status');
  if (!p) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = 'パーティションを選択してください。';
    return;
  }
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> ISOファイルを検索中... (マウントとカーネル自動検出のため時間がかかる場合があります)';
  listEl.innerHTML = '';
  document.getElementById('btn-grub-add').style.display = 'none';

  try {
    const resp = await fetch('/api/grub/isos', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ device: p.name }),
    });
    const data = await resp.json();
    if (!data.success) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = data.error || 'ISO検索に失敗しました';
      return;
    }
    statusEl.className = 'status-msg';
    grubIsoResult = data;
    if (data.isos.length === 0) {
      listEl.innerHTML = '<p class="muted">ISOファイルが見つかりませんでした。</p>';
      return;
    }
    listEl.innerHTML = `<p class="muted" style="margin-bottom:0.5rem;">デバイス: ${escapeHtml(data.device)} | UUID: ${escapeHtml(data.uuid || '（なし）')} — 追加するISOにチェックを入れてください（vmlinuz/initrdは編集可）:</p>` +
      data.isos.map((iso, i) => `
        <div class="package-item" style="flex-wrap:wrap;gap:0.5rem;">
          <label style="display:flex;align-items:center;gap:0.5rem;cursor:pointer;flex:1;min-width:220px;">
            <input type="checkbox" class="grub-iso-check" data-idx="${i}">
            <span>
              <b>${escapeHtml(iso.path)}</b> <span class="muted">(${escapeHtml(iso.size)})</span><br>
              <span class="muted" style="font-size:0.72rem;">起動方式: ${iso.boot_type === 'UNKNOWN' || iso.vmlinuz === 'UNKNOWN' ? '<span class="text-warn">要手動入力</span>' : escapeHtml(iso.boot_type)}</span>
            </span>
          </label>
          <div style="display:flex;gap:0.35rem;font-size:0.72rem;">
            <input type="text" class="grub-iso-vmlinuz" data-idx="${i}" value="${escapeAttr(iso.vmlinuz)}" placeholder="/casper/vmlinuz" style="width:150px;padding:0.25rem 0.4rem;background:var(--bg-base);border:1px solid var(--border);border-radius:4px;color:var(--text-primary);">
            <input type="text" class="grub-iso-initrd" data-idx="${i}" value="${escapeAttr(iso.initrd)}" placeholder="/casper/initrd" style="width:150px;padding:0.25rem 0.4rem;background:var(--bg-base);border:1px solid var(--border);border-radius:4px;color:var(--text-primary);">
          </div>
        </div>`).join('');
    document.getElementById('btn-grub-add').style.display = 'inline-block';
  } catch (e) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  }
}

async function submitGrubAdd() {
  const p = selectedGrubPartition();
  if (!p || !grubIsoResult) return;

  const checks = Array.from(document.querySelectorAll('.grub-iso-check:checked'));
  if (checks.length === 0) {
    showStatus('追加するISOを選択してください', 'error');
    return;
  }

  const isos = checks.map(c => {
    const idx = c.dataset.idx;
    return {
      path: grubIsoResult.isos[idx].path,
      vmlinuz: document.querySelector(`.grub-iso-vmlinuz[data-idx="${idx}"]`).value.trim(),
      initrd: document.querySelector(`.grub-iso-initrd[data-idx="${idx}"]`).value.trim(),
      boot_type: grubIsoResult.isos[idx].boot_type,
    };
  });

  if (isos.some(i => !i.vmlinuz.startsWith('/') || !i.initrd.startsWith('/'))) {
    showStatus('vmlinuz/initrdのパスは「/」で始まる必要があります', 'error');
    return;
  }

  const extract = document.getElementById('grub-iso-extract')?.checked || false;
  const names = isos.map(i => i.path).join('\n');
  if (!confirm(`以下のISO${extract ? 'ブート（取り出し方式）' : 'ループブート'}エントリーを追加しますか？\n\n${names}\n\n追加後、update-grubが実行されます。`)) return;

  const statusEl = document.getElementById('grub-add-status');
  const btn = document.getElementById('btn-grub-add');
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> エントリーを追加中... (update-grubに数十秒かかる場合があります)';
  btn.disabled = true;

  try {
    const resp = await fetch('/api/grub/entries/add', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ device: p.name, isos, extract }),
    });
    const data = await resp.json();
    btn.disabled = false;
    statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
    statusEl.textContent = data.message;
    if (data.success) {
      showStatus('GRUBエントリーを追加しました', 'success');
      grubIsoResult = null;
      document.getElementById('grub-iso-list').innerHTML = '';
      document.getElementById('btn-grub-add').style.display = 'none';
      loadGrub();
    }
  } catch (e) {
    btn.disabled = false;
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  }
}

async function deleteGrubEntry(index, name) {
  if (!confirm(`エントリー「${name}」を削除しますか？\n40_customから削除され、update-grubが実行されます。\n（バックアップは ${'/root/grub-backups/'} に保存されます）`)) return;
  try {
    const resp = await fetch('/api/grub/entries/delete', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ indices: [index] }),
    });
    const data = await resp.json();
    if (data.success) {
      showStatus('エントリーを削除しました', 'success');
    } else {
      showStatus(data.message || '削除に失敗しました', 'error');
    }
    loadGrub();
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

function grubTimeoutOptions(current) {
  const cur = parseInt(current, 10);
  const values = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
  if (!Number.isNaN(cur) && !values.includes(cur)) values.push(cur);
  values.sort((a, b) => a - b);
  return values.map(v =>
    `<option value="${v}"${v === cur ? ' selected' : ''}>${v} 秒</option>`).join('');
}

async function changeGrubTimeout() {
  const sel = document.getElementById('grub-timeout-select');
  const btn = document.getElementById('btn-grub-timeout');
  if (!sel) return;
  const timeout = parseInt(sel.value, 10);
  const statusMsg = document.getElementById('grub-status-msg');
  if (btn) btn.disabled = true;
  if (statusMsg) {
    statusMsg.className = 'status-msg show info';
    statusMsg.innerHTML = '<span class="spinner"></span> GRUB_TIMEOUT を変更中... (update-grubを実行するため数十秒かかる場合があります)';
  }
  try {
    const resp = await fetch('/api/grub/timeout', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ timeout }),
    });
    const data = await resp.json();
    if (statusMsg) {
      statusMsg.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusMsg.textContent = data.message;
    }
    showStatus(data.message, data.success ? 'success' : 'error');
  } catch (e) {
    if (statusMsg) {
      statusMsg.className = 'status-msg show error';
      statusMsg.textContent = `エラー: ${e.message}`;
    }
    showStatus(`エラー: ${e.message}`, 'error');
  }
  if (btn) btn.disabled = false;
  loadGrub();
}

async function armNextBootMenu() {
  const btn = document.getElementById('btn-grub-next-menu');
  if (!confirm('次回のPC起動時のみGRUBメニューを5秒間表示します。\nその次の起動からは元の設定に自動的に戻ります。\n\nよろしいですか？')) return;

  const statusMsg = document.getElementById('grub-status-msg');
  btn.disabled = true;
  statusMsg.className = 'status-msg show info';
  statusMsg.innerHTML = '<span class="spinner"></span> 設定中... (update-grubを実行するため数十秒かかる場合があります)';

  try {
    const resp = await fetch('/api/grub/next-boot-menu', { method: 'POST' });
    const data = await resp.json();
    statusMsg.className = `status-msg show ${data.success ? 'success' : 'error'}`;
    statusMsg.textContent = data.message;
    if (data.success) {
      showStatus('次回起動時にGRUBメニューが表示されます', 'success');
    }
  } catch (e) {
    statusMsg.className = 'status-msg show error';
    statusMsg.textContent = `エラー: ${e.message}`;
  }
  btn.disabled = false;
  loadGrub();
}

async function cleanupGrubBackups() {
  if (!confirm('/etc/grub.d/内の古い40_customバックアップファイルを削除しますか？')) return;
  try {
    const resp = await fetch('/api/grub/cleanup-backups', { method: 'POST' });
    const data = await resp.json();
    showStatus(data.message, data.success ? 'success' : 'error');
    loadGrub();
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
}

let isoDlPollTimer = null;

function stopIsoDlPolling() {
  if (isoDlPollTimer) {
    clearInterval(isoDlPollTimer);
    isoDlPollTimer = null;
  }
}

async function pollIsoDownloadStatus() {
  const statusEl = document.getElementById('grub-iso-dl-status');
  const progress = document.getElementById('grub-iso-dl-progress');
  const bar = document.getElementById('grub-iso-dl-progress-bar');
  const text = document.getElementById('grub-iso-dl-progress-text');
  const btn = document.getElementById('btn-grub-iso-dl');
  const cancelBtn = document.getElementById('btn-grub-iso-dl-cancel');
  let s;
  try {
    const resp = await fetch('/api/grub/iso-download/status');
    s = await resp.json();
  } catch (e) {
    return;
  }
  if (s.running) {
    btn.disabled = true;
    cancelBtn.disabled = false;
    progress.style.display = 'block';
    if (s.total > 0) {
      const pct = Math.min(100, Math.round((s.size / s.total) * 100));
      bar.style.width = pct + '%';
      text.textContent = `${s.filename} — ${formatBytesJS(s.size)} / ${formatBytesJS(s.total)} (${pct}%)`;
    } else {
      bar.style.width = '0%';
      text.textContent = `${s.filename} — ${formatBytesJS(s.size)}`;
    }
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> /iso にダウンロード中...';
    return;
  }
  stopIsoDlPolling();
  progress.style.display = 'none';
  cancelBtn.disabled = true;
  if (s.success === true || s.success === false) {
    btn.disabled = false;
    const debianFileSel = document.getElementById('debian-file-select');
    const debianFileBtn = document.getElementById('btn-debian-files');
    if (debianFileSel) debianFileSel.disabled = false;
    if (debianFileBtn) debianFileBtn.disabled = false;
    if (s.success) {
      statusEl.className = 'status-msg show success';
      statusEl.textContent = `${s.filename} を /iso に保存しました（${formatBytesJS(s.size)}）`;
    } else if (s.cancelled) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = 'ダウンロードをキャンセルしました';
    } else {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `ダウンロード失敗: ${s.log || '不明なエラー'}`;
    }
  }
}

async function downloadIsoFromWeb() {
  const input = document.getElementById('grub-iso-dl-url');
  const statusEl = document.getElementById('grub-iso-dl-status');
  const btn = document.getElementById('btn-grub-iso-dl');
  const url = (input.value || '').trim();
  if (!url) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = 'ISOイメージのURLを入力してください';
    return;
  }
  btn.disabled = true;
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> ダウンロードを開始しています...';
  try {
    const resp = await fetch('/api/grub/iso-download', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ url }),
    });
    const data = await parseApiJson(resp);
    if (!data.success) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = data.message || data.detail || 'ダウンロード開始に失敗しました';
      btn.disabled = false;
      return;
    }
    input.value = '';
    stopIsoDlPolling();
    pollIsoDownloadStatus();
    isoDlPollTimer = setInterval(pollIsoDownloadStatus, 1000);
  } catch (e) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
    btn.disabled = false;
  }
}

async function cancelIsoDownload() {
  if (!confirm('ダウンロードをキャンセルしますか？\n保存中の部分ファイルは削除されます。')) return;
  document.getElementById('btn-grub-iso-dl-cancel').disabled = true;
  try {
    await fetch('/api/grub/iso-download/cancel', { method: 'POST' });
  } catch (e) {}
  pollIsoDownloadStatus();
}

function syncIsoDownloadStatus() {
  fetch('/api/grub/iso-download/status')
    .then(r => r.json())
    .then(s => {
      if (s.running && !isoDlPollTimer) {
        stopIsoDlPolling();
        pollIsoDownloadStatus();
        isoDlPollTimer = setInterval(pollIsoDownloadStatus, 1000);
      }
    })
    .catch(() => {});
}

async function loadDebianVersions() {
  const sel = document.getElementById('debian-version-select');
  const fileBtn = document.getElementById('btn-debian-files');
  if (!sel) return;
  try {
    const resp = await fetch('/api/grub/debian-versions');
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    sel.innerHTML = data.versions.map(v =>
      `<option value="${escapeAttr(v.name)}">${escapeHtml(v.display)}</option>`
    ).join('') || '<option value="">バージョンがありません</option>';
    sel.disabled = false;
    fileBtn.disabled = false;
  } catch (e) {
    sel.innerHTML = '<option value="">バージョン一覧の取得に失敗しました</option>';
    document.getElementById('grub-iso-dl-status').className = 'status-msg show error';
    document.getElementById('grub-iso-dl-status').textContent = `Debianバージョン取得エラー: ${e.message}`;
  }
}

async function loadDebianFiles() {
  const version = document.getElementById('debian-version-select').value;
  const fileSel = document.getElementById('debian-file-select');
  const dlBtn = document.getElementById('btn-grub-iso-dl');
  if (!version || !fileSel) return;
  fileSel.innerHTML = '<option value="">読み込み中...</option>';
  fileSel.disabled = true;
  dlBtn.disabled = true;
  try {
    const resp = await fetch(`/api/grub/debian-files?version=${encodeURIComponent(version)}`);
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    fileSel.innerHTML = data.files.map(f =>
      `<option value="${escapeAttr(f.download_url)}" data-filename="${escapeAttr(f.name)}">${escapeHtml(f.name)}</option>`
    ).join('') || '<option value="">ISOファイルがありません</option>';
    fileSel.disabled = false;
    dlBtn.disabled = false;
  } catch (e) {
    fileSel.innerHTML = '<option value="">ファイル一覧の取得に失敗しました</option>';
    document.getElementById('grub-iso-dl-status').className = 'status-msg show error';
    document.getElementById('grub-iso-dl-status').textContent = `Debianファイル取得エラー: ${e.message}`;
  }
}

async function downloadDebianIso() {
  const fileSel = document.getElementById('debian-file-select');
  const input = document.getElementById('grub-iso-dl-url');
  const statusEl = document.getElementById('grub-iso-dl-status');
  const btn = document.getElementById('btn-grub-iso-dl');
  let url = '';
  if (fileSel && fileSel.value && !fileSel.disabled) {
    url = fileSel.value;
  } else if (input && input.value.trim()) {
    url = input.value.trim();
  }
  if (!url) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = 'ISOファイルを選択するか、URLを入力してください';
    return;
  }
  btn.disabled = true;
  if (fileSel) fileSel.disabled = true;
  const fileBtn = document.getElementById('btn-debian-files');
  if (fileBtn) fileBtn.disabled = true;
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> ダウンロードを開始しています...';
  try {
    const resp = await fetch('/api/grub/iso-download', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ url }),
    });
    const data = await parseApiJson(resp);
    if (!data.success) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = data.message || data.detail || 'ダウンロード開始に失敗しました';
      btn.disabled = false;
      if (fileSel) fileSel.disabled = false;
      if (fileBtn) fileBtn.disabled = false;
      return;
    }
    if (input) input.value = '';
    stopIsoDlPolling();
    pollIsoDownloadStatus();
    isoDlPollTimer = setInterval(pollIsoDownloadStatus, 1000);
  } catch (e) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
    btn.disabled = false;
    if (fileSel) fileSel.disabled = false;
    if (fileBtn) fileBtn.disabled = false;
  }
}

// --- Helpers ---
async function parseApiJson(resp) {
  const text = await resp.text();
  let data = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch (e) {
    throw new Error(`HTTP ${resp.status}: ${text.slice(0, 120) || resp.statusText || 'Invalid response'}`);
  }
  if (!resp.ok) {
    throw new Error((data && (data.detail || data.message)) || `HTTP ${resp.status}`);
  }
  return data;
}

function formatBytesJS(b) {
  if (b >= 1024**3) return (b / 1024**3).toFixed(1) + ' GB';
  if (b >= 1024**2) return (b / 1024**2).toFixed(0) + ' MB';
  if (b >= 1024) return (b / 1024).toFixed(0) + ' KB';
  return b + ' B';
}

function escapeHtml(str) {
  if (!str) return '';
  const div = document.createElement('div');
  div.textContent = str;
  return div.innerHTML;
}

function escapeJs(str) {
  if (str === null || str === undefined) return '';
  return String(str).replace(/\\/g, '\\\\').replace(/'/g, "\\'").replace(/"/g, '\\"').replace(/\n/g, '\\n').replace(/\r/g, '\\r').replace(/</g, '\\x3c').replace(/>/g, '\\x3e');
}

function escapeAttr(str) {
  if (str === null || str === undefined) return '';
  return String(str).replace(/&/g, '&amp;').replace(/"/g, '&quot;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

function showStatus(msg, type) {
  let container = document.getElementById('toast-container');
  if (!container) {
    container = document.createElement('div');
    container.id = 'toast-container';
    container.style.position = 'fixed';
    document.body.appendChild(container);
  }
  const el = document.createElement('div');
  el.className = `status-msg show ${type}`;
  el.textContent = msg;
  container.appendChild(el);
  setTimeout(() => el.remove(), 4000);
}

// --- selfEx ---
// --- selfEx (右ペイン内蔵 / 同一オリジン・同一ポート) ---
// HTTP / WebSocket (ターミナル) は debian-UI が /selfex/ 配下で中継するため、
// 別のポートや Tailscale serve の追加設定なしでそのまま利用できる。
function showSelfexStatus(msg, type) {
  const el = document.getElementById('selfex-status');
  if (!el) return;
  el.className = type ? `status-msg show ${type}` : 'status-msg';
  el.textContent = msg || '';
}

async function loadSelfexPage() {
  const container = document.getElementById('selfex-container');
  if (!container) return;
  container.innerHTML = '<p class="muted">読み込み中<span class="spinner"></span></p>';
  showSelfexStatus('', '');
  try {
    const resp = await fetch('/api/selfex/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderSelfex(data);
  } catch (e) {
    container.innerHTML = `<p class="muted">状態取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

function renderSelfex(data) {
  const container = document.getElementById('selfex-container');
  if (!container) return;

  if (!data.installed) {
    container.innerHTML = `
      <div class="stat-card" style="margin-bottom:1rem;">
        <div style="display:flex;align-items:center;gap:0.5rem;">
          <span style="font-weight:600;">selfEx は未インストールです</span>
          <span class="badge badge-warn">未導入</span>
        </div>
        <div class="muted" style="font-size:0.78rem;margin-top:0.4rem;">
          selfEx (ブラウザ上のファイルマネージャ + ターミナル) をこの PC に導入します。
          同梱ソースからインストールし、Tailscale の公開ポートは増やしません。
          インストールはターミナルで実行されるため、進捗やエラーを確認できます。
        </div>
        <div style="display:flex;justify-content:flex-end;gap:0.5rem;margin-top:0.5rem;">
          <button class="btn btn-primary" onclick="installSelfex()">インストール</button>
        </div>
      </div>`;
    return;
  }

  if (!data.active) {
    showSelfexStatus('selfEx サービスが停止しています。起動後に再度お試しください。', 'error');
  }
  container.innerHTML = '<iframe src="/selfex/" class="selfcode-frame" title="selfEx"></iframe>';
}

function installSelfex() {
  if (!confirm('selfEx をインストールしますか？\n\n'
      + '・この debian-UI に同梱されたソースから導入します\n'
      + '・公開ポートは追加せず、debian-UI と同じポートで利用します\n'
      + '・処理はターミナルで実行されるため、進捗やエラーをその場で確認できます\n'
      + '・完了後に selfEx タブの「更新」を押してください')) return;
  const cmd = 'sudo env '
      + 'SELFEX_LOCAL_SRC="$HOME/workspace/debianui/debianui-main/selfex" '
      + 'SELFEX_SKIP_SERVE=1 '
      + 'bash "$HOME/workspace/debianui/debianui-main/selfex/install-selfex1.sh"';
  sendToTerminal(cmd, 'selfEx のインストールをターミナルで実行します。エラーが出た場合はその場で対応してください。');
}

function updateSelfex() {
  if (!confirm('このリポジトリに同梱された selfEx ソースをインストール先へ反映しますか？\n\n'
      + '・server.js (起動時に生成) / node_modules は保持されます\n'
      + '・反映後に selfex サービスを再起動します')) return;
  const cmd = 'sudo bash "$HOME/workspace/debianui/debianui-main/sync-selfex.sh"';
  sendToTerminal(cmd, 'selfEx のソースを反映します。完了後に selfEx タブの「更新」を押してください。');
}

// --- selfcode (右ペイン内蔵 / 同一オリジン・同一ポート) ---
// selfcode の HTTP/WS は debian-UI が /selfcode/ 配下で中継するため、
// 別のポートや Tailscale serve の追加設定なしでそのまま利用できる。
// インストールはターミナルで実行する (進捗・エラーをその場で確認できるようにするため)。

function showSelfcodeStatus(msg, type) {
  const el = document.getElementById('selfcode-status');
  if (!el) return;
  el.className = type ? `status-msg show ${type}` : 'status-msg';
  el.textContent = msg || '';
}

async function loadSelfcodePage() {
  const container = document.getElementById('selfcode-container');
  if (!container) return;
  container.innerHTML = '<p class="muted">読み込み中<span class="spinner"></span></p>';
  showSelfcodeStatus('', '');
  try {
    const resp = await fetch('/api/selfcode/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderSelfcode(data);
  } catch (e) {
    container.innerHTML = `<p class="muted">状態取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

function renderSelfcode(data) {
  const container = document.getElementById('selfcode-container');
  if (!container) return;

  if (!data.installed) {
    container.innerHTML = `
      <div class="stat-card" style="margin-bottom:1rem;">
        <div style="display:flex;align-items:center;gap:0.5rem;">
          <span style="font-weight:600;">selfcode は未インストールです</span>
          <span class="badge badge-warn">未導入</span>
        </div>
        <div class="muted" style="font-size:0.78rem;margin-top:0.4rem;">
          selfcode (セルフホスト型コードエディタ + opencode 連携) をこの PC に導入します。
          Tailscale の公開ポートは増やさず、debian-UI と同じポート経由で利用します。
          インストールはターミナルで実行されるため、進捗やエラーを確認できます。
        </div>
        <div style="display:flex;justify-content:flex-end;gap:0.5rem;margin-top:0.5rem;">
          <button class="btn btn-primary" onclick="installSelfcode()">インストール</button>
        </div>
      </div>`;
    return;
  }

  if (!data.active) {
    showSelfcodeStatus('selfcode サービスが停止しています。起動後に再度お試しください。', 'error');
  }
  container.innerHTML = '<iframe src="/selfcode/" class="selfcode-frame" title="selfcode"></iframe>';
}

function installSelfcode() {
  if (!confirm('selfcode をインストールしますか？\n\n'
      + '・この debian-UI に同梱されたソースから node サービスとして登録します\n'
      + '・公開ポートは追加せず、debian-UI と同じポートで利用します\n'
      + '・処理はターミナルで実行されるため、進捗やエラーをその場で確認できます\n'
      + '・完了後に selfcode タブの「更新」を押してください')) return;
  const cmd = 'SELFCODE_LOCAL_SRC="$HOME/workspace/debianui/debianui-main/selfcode" '
      + 'SELFCODE_SKIP_SERVE=1 '
      + 'bash "$HOME/workspace/debianui/debianui-main/selfcode/install-selfcode.sh"';
  sendToTerminal(cmd, 'selfcode のインストールをターミナルで実行します。エラーが出た場合はその場で対応してください。');
}

function updateSelfcode() {
  if (!confirm('このリポジトリに同梱された selfcode ソースをインストール先へ反映しますか？\n\n'
      + '・node_modules / 設定データは保持されます\n'
      + '・反映後に selfcode サービスを再起動します')) return;
  const cmd = 'sudo bash "$HOME/workspace/debianui/debianui-main/sync-selfcode.sh"';
  sendToTerminal(cmd, 'selfcode のソースを反映します。完了後に selfcode タブの「更新」を押してください。');
}

// --- Easy Incus ---
// --- Easy Incus (右ペイン内蔵 / 同一オリジン・同一ポート) ---
// HTTP (SSE 含む) / ターミナル WebSocket は /easyincus/ 配下で中継するため、
// 別のポートや Tailscale serve の追加設定なしでそのまま利用できる。
function showEasyIncusStatus(msg, type) {
  const el = document.getElementById('easyincus-status');
  if (!el) return;
  el.className = type ? `status-msg show ${type}` : 'status-msg';
  el.textContent = msg || '';
}

async function loadEasyIncusPage() {
  const container = document.getElementById('easyincus-container');
  if (!container) return;
  container.innerHTML = '<p class="muted">読み込み中<span class="spinner"></span></p>';
  showEasyIncusStatus('', '');
  try {
    const resp = await fetch('/api/easyincus/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderEasyIncus(data);
  } catch (e) {
    container.innerHTML = `<p class="muted">状態取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

function renderEasyIncus(data) {
  const container = document.getElementById('easyincus-container');
  if (!container) return;

  if (!data.installed) {
    container.innerHTML = `
      <div class="stat-card" style="margin-bottom:1rem;">
        <div style="display:flex;align-items:center;gap:0.5rem;">
          <span style="font-weight:600;">Easy Incus は未インストールです</span>
          <span class="badge badge-warn">未導入</span>
        </div>
        <div class="muted" style="font-size:0.78rem;margin-top:0.4rem;">
          Easy Incus (Incus コンテナ管理 UI) をこの PC に導入します。
          同梱ソースからインストールし、Tailscale の公開ポートは増やしません。
          インストールはターミナルで実行されるため、進捗やエラーを確認できます。
        </div>
        <div style="display:flex;justify-content:flex-end;gap:0.5rem;margin-top:0.5rem;">
          <button class="btn btn-primary" onclick="installEasyIncus()">インストール</button>
        </div>
      </div>`;
    return;
  }

  if (!data.active) {
    showEasyIncusStatus('Easy Incus サービスが停止しています。起動後に再度お試しください。', 'error');
  }
  container.innerHTML = '<iframe src="/easyincus/" class="selfcode-frame" title="Easy Incus"></iframe>';
}

function installEasyIncus() {
  if (!confirm('Easy Incus をインストールしますか？\n\n'
      + '・この debian-UI に同梱されたソースから導入します\n'
      + '・公開ポートは追加せず、debian-UI と同じポートで利用します\n'
      + '・処理はターミナルで実行されるため、進捗やエラーをその場で確認できます\n'
      + '・完了後に Easy Incus タブの「更新」を押してください')) return;
  const cmd = 'sudo env '
      + 'EASYINCUS_LOCAL_SRC="$HOME/workspace/debianui/debianui-main/easyincus" '
      + 'EASYINCUS_SKIP_SERVE=1 '
      + 'bash "$HOME/workspace/debianui/debianui-main/easyincus/install-easyincus.sh"';
  sendToTerminal(cmd, 'Easy Incus のインストールをターミナルで実行します。エラーが出た場合はその場で対応してください。');
}

function updateEasyIncus() {
  if (!confirm('このリポジトリに同梱された Easy Incus ソースをインストール先へ反映しますか？\n\n'
      + '・node_modules は保持されます\n'
      + '・反映後に easy-incus サービスを再起動します')) return;
  const cmd = 'sudo bash "$HOME/workspace/debianui/debianui-main/sync-easyincus.sh"';
  sendToTerminal(cmd, 'Easy Incus のソースを反映します。完了後に Easy Incus タブの「更新」を押してください。');
}

// --- VM Manager ---
// --- VM Manager (右ペイン内蔵 / 同一オリジン・同一ポート) ---
// HTTP / SSH WebSocket / noVNC (websockify) は /vmmanager/ 配下で中継するため、
// 別のポートや Tailscale serve の追加設定なしでそのまま利用できる。
function showVMManagerStatus(msg, type) {
  const el = document.getElementById('vmmanager-status');
  if (!el) return;
  el.className = type ? `status-msg show ${type}` : 'status-msg';
  el.textContent = msg || '';
}

async function loadVMManagerPage() {
  const container = document.getElementById('vmmanager-container');
  if (!container) return;
  container.innerHTML = '<p class="muted">読み込み中<span class="spinner"></span></p>';
  showVMManagerStatus('', '');
  try {
    const resp = await fetch('/api/vmmanager/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderVMManager(data);
  } catch (e) {
    container.innerHTML = `<p class="muted">状態取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

function renderVMManager(data) {
  const container = document.getElementById('vmmanager-container');
  if (!container) return;

  if (!data.installed) {
    container.innerHTML = `
      <div class="stat-card" style="margin-bottom:1rem;">
        <div style="display:flex;align-items:center;gap:0.5rem;">
          <span style="font-weight:600;">VM Manager は未インストールです</span>
          <span class="badge badge-warn">未導入</span>
        </div>
        <div class="muted" style="font-size:0.78rem;margin-top:0.4rem;">
          VM Manager (libvirt の VM 管理 + noVNC コンソール + SSH ターミナル) をこの PC に導入します。
          同梱ソース (noVNC 含む) からインストールし、Tailscale の公開ポートは増やしません。
          インストールはターミナルで実行されるため、進捗やエラーを確認できます。
        </div>
        <div style="display:flex;justify-content:flex-end;gap:0.5rem;margin-top:0.5rem;">
          <button class="btn btn-primary" onclick="installVMManager()">インストール</button>
        </div>
      </div>`;
    return;
  }

  if (!data.active) {
    showVMManagerStatus('VM Manager サービスが停止しています。起動後に再度お試しください。', 'error');
  }
  container.innerHTML = '<iframe src="/vmmanager/" class="selfcode-frame" title="VM Manager"></iframe>';
}

function installVMManager() {
  if (!confirm('VM Manager をインストールしますか？\n\n'
      + '・この debian-UI に同梱されたソース (noVNC 含む) から導入します\n'
      + '・公開ポートは追加せず、debian-UI と同じポートで利用します\n'
      + '・処理はターミナルで実行されるため、進捗やエラーをその場で確認できます\n'
      + '・完了後に VM Manager タブの「更新」を押してください')) return;
  const cmd = 'sudo env '
      + 'VMMANAGER_LOCAL_SRC="$HOME/workspace/debianui/debianui-main/vmmanager" '
      + 'VMMANAGER_SKIP_SERVE=1 '
      + 'bash "$HOME/workspace/debianui/debianui-main/vmmanager/install-vmmanager.sh"';
  sendToTerminal(cmd, 'VM Manager のインストールをターミナルで実行します。エラーが出た場合はその場で対応してください。');
}

function updateVMManager() {
  if (!confirm('このリポジトリに同梱された VM Manager ソースをインストール先へ反映しますか？\n\n'
      + '・venv / 生成された設定ファイルは保持されます\n'
      + '・反映後に vm-manage サービスを再起動します')) return;
  const cmd = 'sudo bash "$HOME/workspace/debianui/debianui-main/sync-vmmanager.sh"';
  sendToTerminal(cmd, 'VM Manager のソースを反映します。完了後に VM Manager タブの「更新」を押してください。');
}

// --- リモートデスクトップ (VNC / この PC 専用) ---
// 「VNCで接続」カードだけを表示する (SelfRDP カードはこの環境では動作しないため削除)。
// 接続は debian-UI (3355) 経由で行うため公開ポートは増やさない。
function showRemoteDesktopStatus(msg, type) {
  const el = document.getElementById('remotedesktop-status');
  if (!el) return;
  el.className = type ? `status-msg show ${type}` : 'status-msg';
  el.textContent = msg || '';
}

// 解像度もブラウザ内に保持する (git / サーバーには保存しない)。
function getRdpResolution() {
  let value = '1280x800';
  try { value = localStorage.getItem(RDP_RESOLUTION_KEY) || value; } catch (e) {}
  const allowed = ['1024x768', '1280x800', '1600x900', '1920x1080', '2560x1440', '3440x1440', '3840x2160'];
  return allowed.includes(value) ? value : '1280x800';
}

function saveRdpResolution() {
  const el = document.getElementById('rdp-resolution');
  if (!el) return;
  try { localStorage.setItem(RDP_RESOLUTION_KEY, el.value); } catch (e) {}
}

// 表示サイズは SelfRDP と同じ3種類。既定は「縮小して全体表示」(比率維持・拡大なし)。
function getRdpViewMode() {
  let mode = 'fit';
  try { mode = localStorage.getItem(RDP_VIEWMODE_KEY) || 'fit'; } catch (e) {}
  return ['fit', 'fill', 'native'].includes(mode) ? mode : 'fit';
}

function applyRdpViewMode() {
  const canvas = document.getElementById('rdp-canvas');
  const wrap = document.getElementById('rdp-session');
  const select = document.getElementById('rdp-viewmode');
  if (!canvas || !wrap || !select) return;
  const mode = select.value;
  const cw = canvas.width || 1280;
  const ch = canvas.height || 800;

  if (mode === 'native') {
    canvas.style.width = cw + 'px';
    canvas.style.height = ch + 'px';
    canvas.style.objectFit = 'contain';
    wrap.style.overflow = 'auto';
    // はみ出す場合に中央揃えだと左端までスクロールできないため先頭揃えにする。
    wrap.style.justifyContent = 'flex-start';
    wrap.style.alignItems = 'flex-start';
  } else if (mode === 'fill') {
    canvas.style.width = '100%';
    canvas.style.height = '100%';
    canvas.style.objectFit = 'fill';
    wrap.style.overflow = 'hidden';
    wrap.style.justifyContent = 'center';
    wrap.style.alignItems = 'center';
  } else {
    // 縮小して全体表示: 枠に収まる範囲まで縮小するが、拡大はしない。
    const scale = Math.min(
      (wrap.clientWidth || cw) / cw,
      (wrap.clientHeight || ch) / ch,
      1
    );
    canvas.style.width = Math.floor(cw * scale) + 'px';
    canvas.style.height = Math.floor(ch * scale) + 'px';
    canvas.style.objectFit = 'contain';
    wrap.style.overflow = 'hidden';
    wrap.style.justifyContent = 'center';
    wrap.style.alignItems = 'center';
  }
  try { localStorage.setItem(RDP_VIEWMODE_KEY, mode); } catch (e) {}
}

async function loadRemoteDesktopPage() {
  const container = document.getElementById('remotedesktop-container');
  if (!container) return;
  // 接続中に再描画すると iframe が作り直されてセッションが壊れるため、そのままにする。
  if (vncConnected) {
    showRemoteDesktopStatus('接続中です', 'success');
    return;
  }
  container.innerHTML = '<p class="muted">読み込み中<span class="spinner"></span></p>';
  showRemoteDesktopStatus('', '');
  try {
    const vncResp = await fetch('/api/remotedesktop/novnc/status').catch(() => null);
    const vncData = vncResp ? await vncResp.json().catch(() => ({})) : {};
    renderRemoteDesktop({
      novnc_installed: !!vncData.installed,
      novnc_active: !!vncData.active,
    });
  } catch (e) {
    container.innerHTML = `<p class="muted">状態取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

// 「VNCで接続」カード + noVNC 表示領域。
// OpenCode Desktop の「noVNC同時表示」と同じ VNC サーバー (127.0.0.1:5910) を
// 共用するため、RDP サーバーの設定なしにこのPCを操作できる。
// 埋め込みモード (?view=remotedesktop) では従来どおり表示しない。
function renderVncCard(data) {
  if (document.body.classList.contains('rdp-embed')) return '';
  const badge = data.novnc_active
    ? '<span class="badge badge-active">VNCサーバー稼働中</span>'
    : (data.novnc_installed
      ? '<span class="badge badge-other">VNCサーバー未起動</span>'
      : '<span class="badge badge-warn">VNCサーバー未導入（初回接続時に導入します）</span>');
  const vncSize = getVncSize();
  return `
    <div class="stat-card" style="margin-bottom:1rem;">
      <div style="display:flex;align-items:center;gap:0.5rem;flex-wrap:wrap;">
        <span style="font-weight:600;">VNCで接続</span>
        ${badge}
        <span class="muted" style="font-size:0.78rem;">おすすめ・RDPサーバー設定 不要</span>
      </div>
      <div class="muted" style="font-size:0.78rem;margin-top:0.4rem;">
        VNC サーバー (Wayland: TigerVNC w0vncserver / GNOME リモートデスクトップの VNC / debian-UI 同梱のポータルブリッジ / KRfb のいずれか自動選択、X11: TigerVNC x0vncserver) がこのPCの実画面を配信し、noVNC で操作します。
        RDP サーバー (GNOME リモートデスクトップ) の設定は不要で、VNC パスワードは自動生成されて
        サーバー側 (0600) に保存されるため毎回の入力も不要です。新しい公開ポートは作らず、debian-UI と同じ
        3355 番経由で接続します (「AIブラウザ」の「noVNC同時表示」と同じ VNC サーバーを共用します)。
        Wayland では初回のみ、このPCの画面に画面共有の許可ダイアログが表示されることがあるため実機で
        「許可」してください (記憶され次回以降は自動接続。許可するまで自動で再接続を試み続けます)。
        表示サイズは「小 (既定) / 中 / 大」ボタンで切り替えられます。
      </div>
      <div style="display:flex;justify-content:flex-end;align-items:center;gap:0.5rem;margin-top:0.5rem;flex-wrap:wrap;">
        <span class="muted" style="font-size:0.78rem;margin-right:auto;">表示サイズ:
          <button type="button" class="btn btn-sm ${vncSize === 's' ? 'btn-primary' : 'btn-secondary'}" data-vnc-size="s" onclick="setVncSize('s')">小</button>
          <button type="button" class="btn btn-sm ${vncSize === 'm' ? 'btn-primary' : 'btn-secondary'}" data-vnc-size="m" onclick="setVncSize('m')">中</button>
          <button type="button" class="btn btn-sm ${vncSize === 'l' ? 'btn-primary' : 'btn-secondary'}" data-vnc-size="l" onclick="setVncSize('l')">大</button>
        </span>
        <button class="btn btn-secondary" id="btn-vnc-zenkaku" onclick="sendVncZenkakuHankaku()" disabled>半角/全角</button>
        <button class="btn btn-secondary" id="btn-vnc-screenshot" onclick="saveVncScreenshot()" disabled title="VNC画面をPNG画像として保存します">スクリーンショット</button>
        <button class="btn btn-secondary" id="btn-vnc-fullscreen" onclick="toggleVncFullscreen()" disabled>全画面</button>
        <button class="btn btn-secondary" id="btn-vnc-disconnect" onclick="disconnectRemoteDesktopVnc()" disabled>切断</button>
        <button class="btn btn-primary" id="btn-vnc-connect" onclick="connectRemoteDesktopVnc()">VNCで接続</button>
      </div>
    </div>
    <div id="vnc-session" class="vnc-session vnc-size-${vncSize}" style="display:none;"><iframe id="vnc-frame" title="このPCの画面 (noVNC)" allowfullscreen></iframe></div>`;
}

function renderRemoteDesktop(data) {
  const container = document.getElementById('remotedesktop-container');
  if (!container) return;
  container.innerHTML = renderVncCard(data);
}

// VNC表示サイズ (小=既定の列幅いっぱい / 中 / 大=ウィンドウ幅に近い大きさ)。
// 選択はブラウザ内に保持する (RDPの表示サイズと同じ方式)。
function getVncSize() {
  let size = 's';
  try { size = localStorage.getItem(VNC_SIZE_KEY) || 's'; } catch (e) {}
  return ['s', 'm', 'l'].includes(size) ? size : 's';
}

// 同一オリジンの iframe (noVNC) へリサイズを通知し、自動スケーリングを再計算させる。
// 表示領域のサイズ変更や全画面切替時は、子ウィンドウの resize を待つだけでは
// 拡大されない場合があるため、2フレーム後に明示的に通知する。
function notifyVncResize() {
  requestAnimationFrame(() => requestAnimationFrame(() => {
    const frame = document.getElementById('vnc-frame');
    if (!frame || !frame.contentWindow) return;
    try { frame.contentWindow.dispatchEvent(new frame.contentWindow.Event('resize')); } catch (e) {}
  }));
}

function setVncSize(size) {
  if (!['s', 'm', 'l'].includes(size)) return;
  try { localStorage.setItem(VNC_SIZE_KEY, size); } catch (e) {}
  const sessionEl = document.getElementById('vnc-session');
  if (sessionEl) sessionEl.className = `vnc-session vnc-size-${size}`;
  document.querySelectorAll('[data-vnc-size]').forEach(btn => {
    const active = btn.dataset.vncSize === size;
    btn.classList.toggle('btn-primary', active);
    btn.classList.toggle('btn-secondary', !active);
  });
  notifyVncResize();
}

// 全画面の開始/終了後にも noVNC 側のスケーリングを再計算させる。
document.addEventListener('fullscreenchange', notifyVncResize);

// --- リモートデスクトップ: VNCで接続 (noVNC / VNC サーバー共用) ---
// OpenCode Desktop の「noVNC同時表示」と同じ VNC サーバーを共用する。
// バックエンドが VNC サーバーの導入 (初回のみ)・VNC パスワードの自動生成・
// 127.0.0.1:5910 の VNC サーバー起動を冪等に行うため、RDP サーバーの
// 設定や SelfRDP の導入は不要で、パスワードも毎回入力しなくてよい。
// 表示は同一オリジンの noVNC (vnc.html) を iframe に埋め込む。
// VNC サーバーの導入に sudo パスワードが必要な場合 (パスワードなし sudo が
// 使えない環境) は、Web ターミナルで導入してもらうよう案内する。
function handleVncNeedTerminal(data) {
  if (!data || !data.need_terminal || !data.terminal_command) return false;
  if (!confirm(`${data.message || 'VNC サーバーの導入が必要です。'}\n\nターミナルで以下のコマンドを実行します (sudo パスワードの入力が必要です)。完了したら再度接続してください。\n\n${data.terminal_command}`)) return true;
  sendToTerminal(data.terminal_command + "; echo '[debian-UI] VNC サーバーの導入が完了しました。「リモート操作」タブで再度接続してください。'", 'ターミナルで VNC サーバーの導入を開始します (sudo パスワードを入力してください)');
  return true;
}

async function connectRemoteDesktopVnc() {
  const connectBtn = document.getElementById('btn-vnc-connect');
  if (vncConnected) return;
  if (connectBtn) connectBtn.disabled = true;
  showRemoteDesktopStatus('VNCの準備をしています（初回は VNC サーバーの導入を行います）...', 'info');
  try {
    const resp = await fetch('/api/remotedesktop/novnc-setup', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success && handleVncNeedTerminal(data)) return;
    if (!data.success) throw new Error(data.message || 'VNCの準備に失敗しました');

    // パスワードは URL のクエリ (サーバーログに残る) ではなくフラグメントで渡す
    // (分割ページ static/novnc-screen.html と同じ方式)。取得できない場合は
    // noVNC 側がパスワード入力を求める。スケーリングは実画面の解像度を変えない
    // 「ローカルでスケーリング」を既定にし、承認ダイアログ待ちの間は自動で
    // 再接続を試み続ける (reconnect_max_attempts=0 は無制限)。
    let hash = 'autoconnect=true&resize=scale&reconnect=true&reconnect_delay=1000&reconnect_max_attempts=0';
    try {
      const pr = await fetch('/api/remotedesktop/novnc-password');
      const pd = await pr.json().catch(() => ({}));
      if (pr.ok && pd.success && pd.password) {
        hash += '&password=' + encodeURIComponent(pd.password);
      }
    } catch (e) { /* noVNC 側で入力を求める */ }

    const frame = document.getElementById('vnc-frame');
    const sessionEl = document.getElementById('vnc-session');
    if (!frame || !sessionEl) throw new Error('VNC表示領域が見つかりません');
    frame.src = `${location.origin}/novnc-desktop/vnc.html?r=${Date.now()}#${hash}`;
    sessionEl.style.display = 'block';
    vncConnected = true;
    const disconnectBtn = document.getElementById('btn-vnc-disconnect');
    if (disconnectBtn) disconnectBtn.disabled = false;
    const fullscreenBtn = document.getElementById('btn-vnc-fullscreen');
    if (fullscreenBtn) fullscreenBtn.disabled = false;
    const zenkakuBtn = document.getElementById('btn-vnc-zenkaku');
    if (zenkakuBtn) zenkakuBtn.disabled = false;
    const screenshotBtn = document.getElementById('btn-vnc-screenshot');
    if (screenshotBtn) screenshotBtn.disabled = false;
    showRemoteDesktopStatus(data.message || 'VNCで接続しました', 'success');
    sessionEl.scrollIntoView({ behavior: 'smooth', block: 'start' });
  } catch (e) {
    showRemoteDesktopStatus(`VNCの準備に失敗しました: ${e.message}`, 'error');
  } finally {
    if (connectBtn) connectBtn.disabled = false;
  }
}

function disconnectRemoteDesktopVnc() {
  const frame = document.getElementById('vnc-frame');
  const sessionEl = document.getElementById('vnc-session');
  if (frame) frame.src = 'about:blank';
  if (sessionEl) sessionEl.style.display = 'none';
  vncConnected = false;
  const disconnectBtn = document.getElementById('btn-vnc-disconnect');
  if (disconnectBtn) disconnectBtn.disabled = true;
  const fullscreenBtn = document.getElementById('btn-vnc-fullscreen');
  if (fullscreenBtn) fullscreenBtn.disabled = true;
  const zenkakuBtn = document.getElementById('btn-vnc-zenkaku');
  if (zenkakuBtn) zenkakuBtn.disabled = true;
  const screenshotBtn = document.getElementById('btn-vnc-screenshot');
  if (screenshotBtn) screenshotBtn.disabled = true;
  showRemoteDesktopStatus('VNCを切断しました（VNCサーバー自体は次回の接続を速くするため起動したままです）', 'info');
}

function toggleVncFullscreen() {
  const el = document.getElementById('vnc-session');
  if (!el || el.style.display === 'none') return;
  if (document.fullscreenElement) document.exitFullscreen();
  else if (el.requestFullscreen) el.requestFullscreen();
}

// 「半角/全角」ボタン: noVNC (同一オリジン iframe) へ postMessage で
// XK_Zenkaku_Hankaku (0xff2a) の keysym を渡し、受け側 (vmmanager/novnc/app/ui.js)
// が UI.sendKey で送信する。down 省略 = 押して離す。
function sendVncZenkakuHankaku() {
  const frame = document.getElementById('vnc-frame');
  if (!frame || !frame.contentWindow) return;
  frame.contentWindow.postMessage(
    { type: 'ubuntu-novnc-send-key', keysym: 0xff2a, code: '' },
    location.origin
  );
}

// iframe 内の noVNC 描画 canvas を PNG としてダウンロード保存する。
// canvas の内部解像度はこのPCの実画面の解像度なので、表示倍率に依らない。
function saveVncScreenshot() {
  const frame = document.getElementById('vnc-frame');
  const doc = frame ? frame.contentDocument : null;
  const canvas = doc ? doc.querySelector('canvas') : null;
  if (!canvas || !canvas.width || !canvas.height) {
    showRemoteDesktopStatus('VNC画面がまだ表示されていないため、スクリーンショットを保存できません', 'error');
    return;
  }
  const now = new Date();
  const pad = (n) => String(n).padStart(2, '0');
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  const filename = `screenshot-${stamp}.png`;
  const save = (href) => {
    const a = document.createElement('a');
    a.href = href;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    a.remove();
  };
  if (canvas.toBlob) {
    canvas.toBlob((blob) => {
      if (!blob) {
        showRemoteDesktopStatus('スクリーンショットの作成に失敗しました', 'error');
        return;
      }
      const url = URL.createObjectURL(blob);
      save(url);
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    }, 'image/png');
  } else {
    save(canvas.toDataURL('image/png'));
  }
  // 保存後もそのまま入力を続けられるよう、フォーカスを VNC 画面へ戻す
  if (frame.contentWindow) frame.contentWindow.focus();
}

// IronRDP の WASM は debian-UI と同一オリジンで配信する (公開ポート追加なし)。
async function loadRdpModule() {
  if (!rdpModule) {
    rdpModule = await import('/api/remotedesktop/assets/pkg/ironrdp_web.js');
  }
  // wasm-bindgen の初期化関数は default export (SelfRDP の `import init, {...}` と同じ)。
  // 動的 import では名前空間の .default から取得する必要がある。
  const init = rdpModule.default;
  if (typeof init !== 'function') {
    throw new Error('IronRDP の初期化関数を読み込めませんでした');
  }
  await init();
  rdpModule.setup('info');
  return rdpModule;
}

async function connectRemoteDesktop() {
  const connectBtn = document.getElementById('btn-rdp-connect');
  const username = (document.getElementById('rdp-username')?.value || '').trim();
  const password = document.getElementById('rdp-password')?.value || '';
  const res = (document.getElementById('rdp-resolution')?.value || '1280x800').split('x');
  const width = Number(res[0]) || 1280;
  const height = Number(res[1]) || 800;
  if (!username) {
    showRemoteDesktopStatus('ユーザー名を入力してください', 'error');
    return;
  }
  if (connectBtn) connectBtn.disabled = true;

  try {
    showRemoteDesktopStatus('IronRDP を初期化中...', 'info');
    const mod = await loadRdpModule();

    // 方式は自動判定に固定 (UI では選択させない)。
    let credssp = true;
    try {
      const pr = await fetch('/api/remotedesktop/probe');
      const pj = await pr.json();
      if (pj.ok) credssp = !!pj.credssp;
    } catch (e) { /* 判定できない場合は既定値を使う */ }

    showRemoteDesktopStatus('接続トークンを取得中...', 'info');
    const tr = await fetch('/api/remotedesktop/token');
    const tj = await tr.json().catch(() => ({}));
    if (!tr.ok || !tj.ok) {
      throw new Error(tj.detail || tj.message || 'トークン取得に失敗しました');
    }

    showRemoteDesktopStatus('接続中...', 'info');
    const canvas = document.getElementById('rdp-canvas');
    const protocol = location.protocol === 'https:' ? 'wss' : 'ws';
    const builder = new mod.SessionBuilder()
      .destination('127.0.0.1')
      .proxyAddress(`${protocol}://${location.host}/ws/remotedesktop/jet`)
      .authToken(tj.token)
      .username(username)
      .password(password)
      .desktopSize(new mod.DesktopSize(width, height))
      .renderCanvas(canvas)
      .setCursorStyleCallbackContext(canvas)
      .setCursorStyleCallback(() => {})
      .extension(new mod.Extension('enable_credssp', credssp))
      // 描画軽量化 (壁紙・フォントスムージング・メニューアニメ等を無効化)
      .extension(new mod.Extension('performance_flags', 0x87));

    rdpSession = await builder.connect();
    rdpConnected = true;

    // 認証成功後にだけ保存する (誤ったパスワードを残さないため)。
    // 保存先はブラウザの localStorage のみで、git / サーバーには書き込まない。
    try {
      const saveEl = document.getElementById('rdp-save-password');
      const shouldSave = !saveEl || saveEl.checked;
      localStorage.setItem(RDP_USER_KEY, username);
      if (shouldSave) {
        localStorage.setItem(RDP_SAVE_PASSWORD_KEY, '1');
        localStorage.setItem(RDP_PASSWORD_KEY, password);
      } else {
        localStorage.setItem(RDP_SAVE_PASSWORD_KEY, '0');
        localStorage.removeItem(RDP_PASSWORD_KEY);
      }
    } catch (e) {}

    const sessionEl = document.getElementById('rdp-session');
    if (sessionEl) sessionEl.style.display = 'block';
    bindRemoteDesktopInput(canvas, rdpSession);
    const disconnectBtn = document.getElementById('btn-rdp-disconnect');
    if (disconnectBtn) disconnectBtn.disabled = false;
    showRemoteDesktopStatus('接続しました', 'success');

    const info = await rdpSession.run();
    showRemoteDesktopStatus('セッション終了: ' + (info && info.reason ? info.reason() : '切断'), 'info');
    disconnectRemoteDesktop(false);
  } catch (err) {
    const detail = err && err.backtrace ? err.backtrace() : String(err);
    // サーバー側の認証拒否は "disconnect provider ultimatum" として通知される。
    // この PC のログイン情報が必要であることを明示する。
    if (/ultimatum|authentication|credential|password/i.test(detail)) {
      showRemoteDesktopStatus(
        '認証に失敗しました。このPCのログインユーザー名とパスワードを入力してください。'
        + ' (初期値のユーザー名: ' + escapeHtml((document.getElementById('rdp-username')?.value || '').trim()) + ')',
        'error'
      );
    } else if (rdpConnected) {
      showRemoteDesktopStatus('セッションが切断されました: ' + detail, 'error');
    } else {
      showRemoteDesktopStatus('接続に失敗しました: ' + detail, 'error');
    }
    disconnectRemoteDesktop(false);
  } finally {
    if (connectBtn) connectBtn.disabled = false;
  }
}

function disconnectRemoteDesktop(ask = true) {
  if (ask && rdpSession && !confirm('接続を切断しますか？')) return;
  if (rdpInputAbort) {
    rdpInputAbort.abort();
    rdpInputAbort = null;
  }
  if (rdpResizeObserver) {
    rdpResizeObserver.disconnect();
    rdpResizeObserver = null;
  }
  if (rdpSession) {
    try { rdpSession.shutdown(); } catch (e) {}
    rdpSession = null;
  }
  rdpConnected = false;
  const sessionEl = document.getElementById('rdp-session');
  if (sessionEl) sessionEl.style.display = 'none';
  const disconnectBtn = document.getElementById('btn-rdp-disconnect');
  if (disconnectBtn) disconnectBtn.disabled = true;
  if (ask) showRemoteDesktopStatus('切断しました', 'info');
}

function toggleRdpFullscreen() {
  const el = document.getElementById('rdp-session');
  if (!el || el.style.display === 'none') return;
  if (document.fullscreenElement) document.exitFullscreen();
  else if (el.requestFullscreen) el.requestFullscreen();
}

// SelfRDP と同じ PS/2 スキャンコード表。日本語キーボードの特殊キーも送れるようにする。
const RDP_SCANCODES = {
  KeyA:30,KeyB:48,KeyC:46,KeyD:32,KeyE:18,KeyF:33,KeyG:34,KeyH:35,KeyI:23,KeyJ:36,KeyK:37,KeyL:38,
  KeyM:50,KeyN:49,KeyO:24,KeyP:25,KeyQ:16,KeyR:19,KeyS:31,KeyT:20,KeyU:22,KeyV:47,KeyW:17,KeyX:45,KeyY:21,KeyZ:44,
  Digit0:11,Digit1:2,Digit2:3,Digit3:4,Digit4:5,Digit5:6,Digit6:7,Digit7:8,Digit8:9,Digit9:10,
  Enter:28,Escape:1,Backspace:14,Tab:15,Space:57,ShiftLeft:42,ShiftRight:54,ControlLeft:29,ControlRight:97,
  AltLeft:56,AltRight:100,MetaLeft:91,ArrowUp:72,ArrowDown:80,ArrowLeft:75,ArrowRight:77,
  F1:59,F2:60,F3:61,F4:62,F5:63,F6:64,F7:65,F8:66,F9:67,F10:68,F11:87,F12:88,
  Minus:12,Equal:13,BracketLeft:26,BracketRight:27,Backslash:43,Semicolon:39,Quote:40,
  Comma:51,Period:52,Slash:53,Backquote:41,CapsLock:58,Delete:83,Home:71,End:79,PageUp:73,PageDown:81,
  IntlYen:124,KanaMode:112,Hiragana:113,NonConvert:123,Convert:125,
};

function rdpSendTransaction(events) {
  if (!rdpSession || !rdpModule || !events.length) return;
  const transaction = new rdpModule.InputTransaction();
  events.forEach(e => transaction.addEvent(e));
  try { rdpSession.applyInputs(transaction); } catch (e) {}
}

function sendRdpKeys(codes) {
  if (!rdpSession || !rdpModule) {
    showRemoteDesktopStatus('接続中ではありません', 'error');
    return;
  }
  rdpSendTransaction(codes.map(c => rdpModule.DeviceEvent.keyPressed(c)));
  setTimeout(() => {
    rdpSendTransaction(codes.slice().reverse().map(c => rdpModule.DeviceEvent.keyReleased(c)));
  }, 90);
  const canvas = document.getElementById('rdp-canvas');
  if (canvas) canvas.focus();
}

function bindRemoteDesktopInput(canvas, session) {
  if (rdpInputAbort) rdpInputAbort.abort();
  const ac = new AbortController();
  rdpInputAbort = ac;
  const opt = { signal: ac.signal };

  canvas.addEventListener('mousemove', e => {
    const r = canvas.getBoundingClientRect();
    const cw = canvas.width || 1280, ch = canvas.height || 800;
    const mode = (document.getElementById('rdp-viewmode')?.value) || getRdpViewMode();
    let x, y;
    if (mode === 'fill') {
      // 比率を無視して枠いっぱいに伸ばしているため、縦横別に換算する。
      x = (e.clientX - r.left) * cw / r.width;
      y = (e.clientY - r.top) * ch / r.height;
    } else {
      // fit / native は要素自体が比率維持でリサイズされるためレターボックスは無い。
      const s = Math.min(r.width / cw, r.height / ch) || 1;
      x = (e.clientX - r.left) / s;
      y = (e.clientY - r.top) / s;
    }
    rdpSendTransaction([rdpModule.DeviceEvent.mouseMove(x, y)]);
  }, opt);
  canvas.addEventListener('mousedown', e => rdpSendTransaction([rdpModule.DeviceEvent.mouseButtonPressed(e.button)]), opt);
  canvas.addEventListener('mouseup', e => rdpSendTransaction([rdpModule.DeviceEvent.mouseButtonReleased(e.button)]), opt);
  canvas.addEventListener('wheel', e => {
    e.preventDefault();
    rdpSendTransaction([rdpModule.DeviceEvent.wheelRotations(true, e.deltaY > 0 ? -1 : 1, 0)]);
  }, { passive: false, signal: ac.signal });
  canvas.addEventListener('keydown', e => {
    const sc = RDP_SCANCODES[e.code];
    if (sc !== undefined) {
      e.preventDefault();
      rdpSendTransaction([rdpModule.DeviceEvent.keyPressed(sc)]);
    }
  }, opt);
  canvas.addEventListener('keyup', e => {
    const sc = RDP_SCANCODES[e.code];
    if (sc !== undefined) {
      e.preventDefault();
      rdpSendTransaction([rdpModule.DeviceEvent.keyReleased(sc)]);
    }
  }, opt);

  // 表示モードを適用する。IronRDP が canvas の実サイズを決めるのはrun()開始後なので、
  // すぐ + 少し遅れてにも適用し直す (SelfRDP と同じ)。
  applyRdpViewMode();
  setTimeout(applyRdpViewMode, 200);
  setTimeout(applyRdpViewMode, 1000);
  if (rdpResizeObserver) rdpResizeObserver.disconnect();
  if (typeof ResizeObserver !== 'undefined') {
    rdpResizeObserver = new ResizeObserver(() => applyRdpViewMode());
    rdpResizeObserver.observe(document.getElementById('rdp-session'));
  }
  window.addEventListener('resize', applyRdpViewMode, { signal: ac.signal });
  canvas.focus();
}

// --- Disk Manager ---
// --- Disk Manager (右ペイン内蔵 / 同一オリジン・同一ポート) ---
// HTTP (SSE 含む) は debian-UI が /diskmanager/ 配下で中継するため、
// 別のポートや Tailscale serve の追加設定なしでそのまま利用できる。
function showDiskManagerStatus(msg, type) {
  const el = document.getElementById('diskmanager-status');
  if (!el) return;
  el.className = type ? `status-msg show ${type}` : 'status-msg';
  el.textContent = msg || '';
}

async function loadDiskManagerPage() {
  const container = document.getElementById('diskmanager-container');
  if (!container) return;
  container.innerHTML = '<p class="muted">読み込み中<span class="spinner"></span></p>';
  showDiskManagerStatus('', '');
  try {
    const resp = await fetch('/api/diskmanager/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderDiskManager(data);
  } catch (e) {
    container.innerHTML = `<p class="muted">状態取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

function renderDiskManager(data) {
  const container = document.getElementById('diskmanager-container');
  if (!container) return;

  if (!data.installed) {
    container.innerHTML = `
      <div class="stat-card" style="margin-bottom:1rem;">
        <div style="display:flex;align-items:center;gap:0.5rem;">
          <span style="font-weight:600;">Disk Manager は未インストールです</span>
          <span class="badge badge-warn">未導入</span>
        </div>
        <div class="muted" style="font-size:0.78rem;margin-top:0.4rem;">
          Disk Manager (パーティション操作・S.M.A.R.T.・クローン/レスキューなど) をこの PC に導入します。
          同梱ソースからインストールし、Tailscale の公開ポートは増やしません。
          インストールはターミナルで実行されるため、進捗やエラーを確認できます。
        </div>
        <div style="display:flex;justify-content:flex-end;gap:0.5rem;margin-top:0.5rem;">
          <button class="btn btn-primary" onclick="installDiskManager()">インストール</button>
        </div>
      </div>`;
    return;
  }

  if (!data.active) {
    showDiskManagerStatus('Disk Manager サービスが停止しています。起動後に再度お試しください。', 'error');
  }
  container.innerHTML = '<iframe src="/diskmanager/" class="selfcode-frame" title="Disk Manager"></iframe>';
}

function installDiskManager() {
  if (!confirm('Disk Manager をインストールしますか？\n\n'
      + '・この debian-UI に同梱されたソースから導入します\n'
      + '・公開ポートは追加せず、debian-UI と同じポートで利用します\n'
      + '・処理はターミナルで実行されるため、進捗やエラーをその場で確認できます\n'
      + '・完了後に Disk Manager タブの「更新」を押してください')) return;
  // ターミナルはプライマリユーザーで動くため、root 必須のインストーラは sudo env で実行する。
  const cmd = 'sudo env '
      + 'DISKMANAGER_LOCAL_SRC="$HOME/workspace/debianui/debianui-main/diskmanager" '
      + 'DISKMANAGER_SKIP_SERVE=1 '
      + 'bash "$HOME/workspace/debianui/debianui-main/diskmanager/install.sh"';
  sendToTerminal(cmd, 'Disk Manager のインストールをターミナルで実行します。エラーが出た場合はその場で対応してください。');
}

function updateDiskManager() {
  if (!confirm('このリポジトリに同梱された Disk Manager ソースをインストール先へ反映しますか？\n\n'
      + '・logs などの生成物は保持されます\n'
      + '・反映後に diskmanager サービスを再起動します')) return;
  const cmd = 'sudo bash "$HOME/workspace/debianui/debianui-main/sync-diskmanager.sh"';
  sendToTerminal(cmd, 'Disk Manager のソースを反映します。完了後に Disk Manager タブの「更新」を押してください。');
}

// --- Backup / Restore ---
let backupStatusData = null;

// --- Clonezilla ISO Download ---
let czDlPollTimer = null;

function stopCzDlPolling() {
  if (czDlPollTimer) {
    clearInterval(czDlPollTimer);
    czDlPollTimer = null;
  }
}

async function loadClonezillaVersions() {
  const sel = document.getElementById('cz-version-select');
  const fileBtn = document.getElementById('btn-cz-files');
  try {
    const resp = await fetch('/api/backup/clonezilla-versions');
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    sel.innerHTML = data.versions.map(v =>
      `<option value="${escapeAttr(v.name)}">${escapeHtml(v.name)}</option>`
    ).join('') || '<option value="">バージョンがありません</option>';
    sel.disabled = false;
    fileBtn.disabled = false;
  } catch (e) {
    sel.innerHTML = '<option value="">バージョン一覧の取得に失敗しました</option>';
    showBackupStatus(`Clonezillaバージョン取得エラー: ${e.message}`, 'error');
  }
}

async function loadClonezillaFiles() {
  const version = document.getElementById('cz-version-select').value;
  const fileSel = document.getElementById('cz-file-select');
  const dlBtn = document.getElementById('btn-cz-dl');
  if (!version) return;
  fileSel.innerHTML = '<option value="">読み込み中...</option>';
  fileSel.disabled = true;
  dlBtn.disabled = true;
  try {
    const resp = await fetch(`/api/backup/clonezilla-files?version=${encodeURIComponent(version)}`);
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    fileSel.innerHTML = data.files.map(f =>
      `<option value="${escapeAttr(f.download_url)}" data-filename="${escapeAttr(f.name)}">${escapeHtml(f.name)}</option>`
    ).join('') || '<option value="">ISOファイルがありません</option>';
    fileSel.disabled = false;
    dlBtn.disabled = false;
  } catch (e) {
    fileSel.innerHTML = '<option value="">ファイル一覧の取得に失敗しました</option>';
    showBackupStatus(`Clonezillaファイル取得エラー: ${e.message}`, 'error');
  }
}

async function pollCzDownloadStatus() {
  const statusEl = document.getElementById('cz-dl-status');
  const progress = document.getElementById('cz-dl-progress');
  const bar = document.getElementById('cz-dl-progress-bar');
  const text = document.getElementById('cz-dl-progress-text');
  const dlBtn = document.getElementById('btn-cz-dl');
  const cancelBtn = document.getElementById('btn-cz-dl-cancel');
  let s;
  try {
    const resp = await fetch('/api/grub/iso-download/status');
    s = await resp.json();
  } catch (e) {
    return;
  }
  if (s.running) {
    dlBtn.disabled = true;
    cancelBtn.disabled = false;
    progress.style.display = 'block';
    if (s.total > 0) {
      const pct = Math.min(100, Math.round((s.size / s.total) * 100));
      bar.style.width = pct + '%';
      text.textContent = `${s.filename} — ${formatBytesJS(s.size)} / ${formatBytesJS(s.total)} (${pct}%)`;
    } else {
      bar.style.width = '0%';
      text.textContent = `${s.filename} — ${formatBytesJS(s.size)}`;
    }
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> /iso にダウンロード中...';
    return;
  }
  stopCzDlPolling();
  progress.style.display = 'none';
  cancelBtn.disabled = true;
  if (s.success === true || s.success === false) {
    dlBtn.disabled = false;
    document.getElementById('cz-file-select').disabled = false;
    document.getElementById('btn-cz-files').disabled = false;
    if (s.success) {
      statusEl.className = 'status-msg show success';
      statusEl.textContent = `${s.filename} を /iso に保存しました（${formatBytesJS(s.size)}）`;
      loadBackupStatus();
    } else if (s.cancelled) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = 'ダウンロードをキャンセルしました';
    } else {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `ダウンロード失敗: ${s.log || '不明なエラー'}`;
    }
  }
}

async function downloadClonezillaIso() {
  const fileSel = document.getElementById('cz-file-select');
  const statusEl = document.getElementById('cz-dl-status');
  const dlBtn = document.getElementById('btn-cz-dl');
  const opt = fileSel.options[fileSel.selectedIndex];
  const url = fileSel.value;
  const filename = opt ? opt.dataset.filename : '';
  if (!url || !filename) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = 'ISOファイルを選択してください';
    return;
  }
  dlBtn.disabled = true;
  fileSel.disabled = true;
  document.getElementById('btn-cz-files').disabled = true;
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> ダウンロードを開始しています...';
  try {
    const resp = await fetch('/api/backup/clonezilla-download', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ url, filename }),
    });
    const data = await parseApiJson(resp);
    if (!data.success) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = data.message || data.detail || 'ダウンロード開始に失敗しました';
      dlBtn.disabled = false;
      fileSel.disabled = false;
      document.getElementById('btn-cz-files').disabled = false;
      return;
    }
    stopCzDlPolling();
    pollCzDownloadStatus();
    czDlPollTimer = setInterval(pollCzDownloadStatus, 1000);
  } catch (e) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
    dlBtn.disabled = false;
    fileSel.disabled = false;
    document.getElementById('btn-cz-files').disabled = false;
  }
}

async function cancelClonezillaDownload() {
  if (!confirm('ダウンロードをキャンセルしますか？\n保存中の部分ファイルは削除されます。')) return;
  document.getElementById('btn-cz-dl-cancel').disabled = true;
  try {
    await fetch('/api/grub/iso-download/cancel', { method: 'POST' });
  } catch (e) {}
  pollCzDownloadStatus();
}

function syncCzDownloadStatus() {
  fetch('/api/grub/iso-download/status')
    .then(r => r.json())
    .then(s => {
      if (s.running && !czDlPollTimer) {
        stopCzDlPolling();
        pollCzDownloadStatus();
        czDlPollTimer = setInterval(pollCzDownloadStatus, 1000);
      }
    })
    .catch(() => {});
}

async function loadBackupPage() {
  loadBackupStatus();
  loadBackupPartitions();
  loadClonezillaVersions();
  syncCzDownloadStatus();
}

function setBackupControlsEnabled(enabled) {
  ['backup-dest-select', 'btn-backup-run', 'restore-src-select', 'btn-restore-scan', 'restore-img-select', 'btn-restore-run'].forEach(id => {
    const el = document.getElementById(id);
    if (el) el.disabled = !enabled;
  });
}

async function loadBackupStatus() {
  const envEl = document.getElementById('backup-env-status');
  try {
    const resp = await fetch('/api/backup/status');
    backupStatusData = await resp.json();
    const d = backupStatusData;

    let html =
      `<div>Clonezilla ISO: ${d.iso_found
        ? `<span class="text-success">検出</span> (${escapeHtml(d.iso_path || '?')})`
        : `<span class="text-danger">見つかりません</span> (/iso/${'clonezilla-live-*.iso'})`}</div>` +
      `<div>保存用パーティション (/iso): ${d.iso_mounted
        ? `<span class="text-success">マウント済み</span> (${escapeHtml(d.iso_source || '?')}${d.iso_fstype ? ', ' + escapeHtml(d.iso_fstype) : ''}${d.iso_size ? ', ' + escapeHtml(d.iso_size) : ''})`
        : '<span class="text-warn">未マウント</span>'}</div>`;
    if (d.secure_boot) {
      html += `<div class="text-warn" style="margin-top:0.3rem;">⚠ Secure Boot が有効です。ISOループバックブートは起動できないため、無効化してください。</div>`;
    }
    if (!d.grub_saved) {
      html += `<div class="muted" style="margin-top:0.3rem;">注: 初回実行時に GRUB_DEFAULT=saved へ自動変更されます（update-grub が追加で走ります）。</div>`;
    }
    if (!d.iso_found || !d.iso_mounted) {
      html += `<div class="text-warn" style="margin-top:0.3rem;">${!d.iso_mounted
        ? '/iso に保存用パーティションをマウントしてください。'
        : `${escapeHtml('/iso')} に clonezilla-live-*.iso を配置してください。`}</div>`;
    }
    envEl.innerHTML = html;
    setBackupControlsEnabled(d.iso_found && d.iso_mounted);
  } catch (e) {
    envEl.innerHTML = `<span class="text-danger">状態の取得に失敗しました: ${escapeHtml(e.message)}</span>`;
  }
}

async function loadBackupPartitions() {
  const destSel = document.getElementById('backup-dest-select');
  const srcSel = document.getElementById('restore-src-select');
  try {
    const resp = await fetch('/api/backup/partitions');
    if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
    const data = await resp.json();
    const options = data.partitions.map(p => {
      const label = [p.device, p.size, p.fstype || '(fs不明)', p.mountpoint ? `mount=${p.mountpoint}` : null]
        .filter(Boolean).join(' / ');
      return `<option value="${escapeAttr(p.device)}">${escapeHtml(label)}</option>`;
    }).join('');
    destSel.innerHTML = options || '<option value="">パーティションがありません</option>';
    srcSel.innerHTML = options || '<option value="">パーティションがありません</option>';
  } catch (e) {
    destSel.innerHTML = '<option value="">パーティション一覧の取得に失敗しました</option>';
    srcSel.innerHTML = '<option value="">パーティション一覧の取得に失敗しました</option>';
    showBackupStatus(`パーティション一覧の取得エラー: ${e.message}`, 'error');
  }
}

function showBackupStatus(msg, type) {
  const el = document.getElementById('backup-status-msg');
  el.textContent = msg;
  el.className = `status-msg show ${type}`;
  clearTimeout(el._timer);
  el._timer = setTimeout(() => { el.className = 'status-msg'; }, 6000);
}

async function sendToTerminal(cmd, infoMsg) {
  switchTab('terminal');
  if (infoMsg) showStatus(infoMsg, 'info');
  const startTime = Date.now();
  const trySend = () => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      setTimeout(() => {
        ws.send(JSON.stringify({ type: 'input', data: cmd + '\n' }));
      }, 300);
    } else if (Date.now() - startTime < 8000) {
      setTimeout(trySend, 150);
    } else {
      showStatus('ターミナルに接続できませんでした', 'error');
    }
  };
  trySend();
}

async function prepareClonezillaRun(mode, device, image, confirmMsg) {
  if (!confirm(confirmMsg)) return false;
  setBackupControlsEnabled(false);
  showBackupStatus('GRUBエントリを準備中... (update-grub のため数十秒かかります)', 'info');
  try {
    const resp = await fetch('/api/backup/run', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ mode, device, image }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok || !data.success) {
      throw new Error(data.detail || `HTTP ${resp.status}`);
    }
    showBackupStatus(`${data.message}\nまもなく再起動します...`, 'info');
    setTimeout(async () => {
      await fetch('/api/system/reboot', { method: 'POST' });
    }, 2000);
    return true;
  } catch (e) {
    showBackupStatus(`準備エラー: ${e.message}`, 'error');
    setBackupControlsEnabled(true);
    return false;
  }
}

async function runBackup() {
  const device = document.getElementById('backup-dest-select').value;
  if (!device) {
    showBackupStatus('保存先パーティションを選択してください', 'error');
    return;
  }
  await prepareClonezillaRun('backup', device, '',
    `バックアップを開始しますか？\n\n保存先パーティション: ${device}\n\n・GRUBエントリを作成して自動的に再起動します\n・再起動後、Clonezilla Live がバックアップを行い、完了後に自動で再起動します`);
}

async function loadRestoreImages() {
  const srcSel = document.getElementById('restore-src-select');
  const imgSel = document.getElementById('restore-img-select');
  const device = srcSel.value;
  if (!device) {
    showBackupStatus('パーティションを選択してください', 'error');
    return;
  }
  const scanBtn = document.getElementById('btn-restore-scan');
  scanBtn.disabled = true;
  imgSel.innerHTML = '<option value="">検索中...</option>';
  try {
    const resp = await fetch('/api/backup/images', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ device }),
    });
    if (!resp.ok) {
      const err = await resp.json().catch(() => ({}));
      throw new Error(err.detail || `HTTP ${resp.status}`);
    }
    const data = await resp.json();
    if (data.images.length === 0) {
      imgSel.innerHTML = `<option value="">バックアップイメージが見つかりません (${escapeHtml(data.prefix)}-*)</option>`;
      showBackupStatus(`${device} にバックアップイメージが見つかりませんでした`, 'error');
      return;
    }
    imgSel.innerHTML = data.images.map(img =>
      `<option value="${escapeAttr(img)}">${escapeHtml(img)}</option>`).join('');
    showBackupStatus(`${data.images.length} 件のバックアップイメージが見つかりました`, 'success');
  } catch (e) {
    imgSel.innerHTML = '<option value="">イメージ一覧の取得に失敗しました</option>';
    showBackupStatus(`イメージ一覧の取得エラー: ${e.message}`, 'error');
  } finally {
    scanBtn.disabled = false;
  }
}

async function runRestore() {
  const device = document.getElementById('restore-src-select').value;
  const image = document.getElementById('restore-img-select').value;
  if (!device || !image) {
    showBackupStatus('パーティションとイメージを選択してください', 'error');
    return;
  }
  await prepareClonezillaRun('restore', device, image,
    `復元を開始しますか？\n\n復元元パーティション: ${device}\nバックアップイメージ: ${image}\n\n⚠️ 現在のシステムは選択したバックアップの内容で上書きされます\n⚠️ GRUBエントリを作成して自動的に再起動し、Clonezilla Live が復元を行います\n⚠️ 処理中に電源を切らないでください`);
}

// --- Timeshift ---
let timeshiftStatusData = null;
let timeshiftExcludes = [];
let timeshiftExcludesDirty = false;
let tsExcludeLoadSeq = 0;
let timeshiftMode = 'rsync';
let timeshiftSchedule = null;
let timeshiftScheduleDirty = false;

const TS_SCHEDULE_TYPES = ['monthly', 'weekly', 'daily', 'hourly', 'boot'];
const TS_SCHEDULE_LABELS = { monthly: '毎月', weekly: '毎週', daily: '毎日', hourly: '毎時', boot: '起動後' };

function applyTimeshiftModeUi() {
  const rsyncEl = document.getElementById('ts-mode-rsync');
  const btrfsEl = document.getElementById('ts-mode-btrfs');
  const noteEl = document.getElementById('ts-mode-note');
  if (!rsyncEl || !btrfsEl) return;
  const installed = !!(timeshiftStatusData && timeshiftStatusData.installed);
  const btrfsOk = !!(timeshiftStatusData && timeshiftStatusData.btrfs_available);
  rsyncEl.disabled = !installed;
  btrfsEl.disabled = !installed || !btrfsOk;
  if (timeshiftStatusData && timeshiftStatusData.configured_mode === 'btrfs' && btrfsOk) {
    timeshiftMode = 'btrfs';
  } else {
    timeshiftMode = 'rsync';
  }
  rsyncEl.checked = timeshiftMode === 'rsync';
  btrfsEl.checked = timeshiftMode === 'btrfs';
  if (noteEl) {
    noteEl.textContent = installed
      ? (btrfsOk ? '' : '※ ルートファイルシステムが btrfs ではないため btrfs モードは使用できません')
      : '';
  }
}

async function setTimeshiftMode(mode) {
  const prev = timeshiftMode;
  const rsyncEl = document.getElementById('ts-mode-rsync');
  const btrfsEl = document.getElementById('ts-mode-btrfs');
  try {
    const resp = await fetch('/api/timeshift/mode', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ mode }),
    });
    const data = await resp.json();
    if (!data.success) {
      showTimeshiftStatus(data.message || 'スナップショット形式の変更に失敗しました', 'error');
      if (rsyncEl) rsyncEl.checked = prev === 'rsync';
      if (btrfsEl) btrfsEl.checked = prev === 'btrfs';
      return;
    }
    timeshiftMode = mode;
    if (timeshiftStatusData) timeshiftStatusData.configured_mode = mode;
    showTimeshiftStatus(`スナップショット形式を ${mode} に設定しました`, 'success');
  } catch (e) {
    showTimeshiftStatus(`エラー: ${e.message}`, 'error');
    if (rsyncEl) rsyncEl.checked = prev === 'rsync';
    if (btrfsEl) btrfsEl.checked = prev === 'btrfs';
  }
}

async function loadTimeshiftPage() {
  loadTimeshiftStatus();
  timeshiftExcludesDirty = false;
  loadTimeshiftSnapshots();
}

async function loadTimeshiftStatus() {
  const envEl = document.getElementById('timeshift-env-status');
  const installBtn = document.getElementById('btn-timeshift-install');
  const createBtn = document.getElementById('btn-timeshift-create');
  const saveBtn = document.getElementById('btn-timeshift-save-excludes');
  const refreshBtn = document.getElementById('btn-timeshift-refresh');
  const scheduleBtn = document.getElementById('btn-timeshift-save-schedule');
  try {
    const resp = await fetch('/api/timeshift/status');
    timeshiftStatusData = await resp.json();
    if (timeshiftStatusData.installed) {
      const modeLabel = timeshiftStatusData.mode === 'btrfs' ? 'btrfs モード' : timeshiftStatusData.mode === 'rsync' ? 'rsync モード' : '不明';
      envEl.innerHTML = `<span class="text-success">✔ インストール済み</span> <span class="muted">(${escapeHtml(modeLabel)})</span>`;
      installBtn.style.display = 'none';
      createBtn.disabled = false;
      saveBtn.disabled = false;
      refreshBtn.disabled = false;
      if (scheduleBtn) scheduleBtn.disabled = false;
    } else {
      envEl.innerHTML = `<span class="text-danger">未インストール</span>`;
      installBtn.disabled = false;
      installBtn.style.display = '';
      createBtn.disabled = true;
      saveBtn.disabled = true;
      refreshBtn.disabled = true;
      if (scheduleBtn) scheduleBtn.disabled = true;
    }
    applyTimeshiftModeUi();
  } catch (e) {
    envEl.innerHTML = `<span class="text-danger">状態の取得に失敗しました: ${escapeHtml(e.message)}</span>`;
  }
}

async function installTimeshift() {
  const btn = document.getElementById('btn-timeshift-install');
  if (!confirm('Timeshift のインストールを開始しますか？')) return;
  btn.disabled = true;
  const cmd = 'sudo apt update && sudo apt install -y timeshift';
  await sendToTerminal(cmd, 'Timeshift をインストール中...');
}

function renderTimeshiftExcludes() {
  const container = document.getElementById('timeshift-exclude-list');
  if (!container) return;
  if (!timeshiftExcludes || timeshiftExcludes.length === 0) {
    container.innerHTML = '<p class="muted" style="font-size:0.85rem;margin:0.25rem 0;">除外フォルダはありません（すべてのファイルが対象）</p>';
    return;
  }
  let html = '<div style="display:flex;flex-direction:column;gap:0.35rem;">';
  timeshiftExcludes.forEach((path, idx) => {
    html += `
      <div style="display:flex;align-items:center;justify-content:space-between;gap:0.5rem;background:var(--bg-elevated, #1f2128);border:1px solid var(--border);border-radius:4px;padding:0.3rem 0.55rem;font-family:monospace;font-size:0.83rem;">
        <span style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap;" title="${escapeHtml(path)}">${escapeHtml(path)}</span>
        <button type="button" class="btn btn-danger btn-sm" onclick="removeTimeshiftExclude(${idx})" title="除外を解除" style="padding:0.1rem 0.45rem;font-size:0.85rem;line-height:1.2;flex-shrink:0;">－</button>
      </div>`;
  });
  html += '</div>';
  container.innerHTML = html;
}

function addTimeshiftExclude() {
  const input = document.getElementById('timeshift-new-exclude');
  if (!input) return;
  const path = input.value.trim();
  if (!path) return;
  if (timeshiftExcludes.includes(path)) {
    showTimeshiftStatus('そのパスは既に除外リストに含まれています', 'error');
    return;
  }
  timeshiftExcludes.push(path);
  timeshiftExcludesDirty = true;
  input.value = '';
  renderTimeshiftExcludes();
}

function addTimeshiftExcludePath(path) {
  path = (path || '').trim();
  if (!path) return;
  if (timeshiftExcludes.includes(path)) {
    showTimeshiftStatus('そのパスは既に除外リストに含まれています', 'error');
    return;
  }
  timeshiftExcludes.push(path);
  timeshiftExcludesDirty = true;
  renderTimeshiftExcludes();
}

function removeTimeshiftExclude(idx) {
  if (idx >= 0 && idx < timeshiftExcludes.length) {
    timeshiftExcludes.splice(idx, 1);
    timeshiftExcludesDirty = true;
    renderTimeshiftExcludes();
  }
}

async function saveTimeshiftExcludes() {
  const btn = document.getElementById('btn-timeshift-save-excludes');
  btn.disabled = true;
  btn.textContent = '保存中...';
  try {
    const resp = await fetch('/api/timeshift/excludes', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ excludes: timeshiftExcludes }),
    });
    const data = await resp.json();
    if (data.success) {
      timeshiftExcludesDirty = false;
      showTimeshiftStatus('除外設定を保存しました', 'success');
      loadTimeshiftSnapshots();
    } else {
      showTimeshiftStatus(data.message || '除外設定の保存に失敗しました', 'error');
    }
  } catch (e) {
    showTimeshiftStatus(`エラー: ${e.message}`, 'error');
  } finally {
    btn.disabled = false;
    btn.textContent = '除外設定を保存';
  }
}

function renderTimeshiftSchedule() {
  const container = document.getElementById('timeshift-schedule-rows');
  const emailEl = document.getElementById('ts-cron-no-email');
  if (!container || !timeshiftSchedule) return;
  let html = '';
  for (const t of TS_SCHEDULE_TYPES) {
    const s = timeshiftSchedule[t];
    html += `
      <div style="display:flex;align-items:center;gap:0.75rem;">
        <label style="display:flex;align-items:center;gap:0.45rem;margin:0;width:6rem;cursor:pointer;font-size:0.9rem;">
          <input type="checkbox" id="ts-sched-${t}" ${s.enabled ? 'checked' : ''} onchange="onTimeshiftScheduleToggle('${t}')">
          ${TS_SCHEDULE_LABELS[t]}
        </label>
        <span style="font-size:0.9rem;">保持数</span>
        <span id="ts-keep-${t}" style="min-width:2.5rem;text-align:center;font-family:monospace;font-size:0.9rem;">${s.keep}</span>
        <button type="button" class="btn btn-secondary btn-sm" onclick="changeTimeshiftKeep('${t}', -1)" style="padding:0.1rem 0.55rem;">－</button>
        <button type="button" class="btn btn-secondary btn-sm" onclick="changeTimeshiftKeep('${t}', 1)" style="padding:0.1rem 0.55rem;">＋</button>
      </div>`;
  }
  container.innerHTML = html;
  if (emailEl) emailEl.checked = !!timeshiftSchedule.stop_cron_emails;
  timeshiftScheduleDirty = false;
  updateTimeshiftScheduleNote();
}

function onTimeshiftScheduleToggle(type) {
  const el = document.getElementById(`ts-sched-${type}`);
  if (timeshiftSchedule && el) timeshiftSchedule[type].enabled = el.checked;
  markTimeshiftScheduleDirty();
}

function changeTimeshiftKeep(type, delta) {
  if (!timeshiftSchedule) return;
  const s = timeshiftSchedule[type];
  s.keep = Math.min(99, Math.max(1, s.keep + delta));
  const el = document.getElementById(`ts-keep-${type}`);
  if (el) el.textContent = s.keep;
  markTimeshiftScheduleDirty();
}

function markTimeshiftScheduleDirty() {
  timeshiftScheduleDirty = true;
  updateTimeshiftScheduleNote();
}

function updateTimeshiftScheduleNote() {
  const note = document.getElementById('timeshift-schedule-note');
  if (note) note.textContent = timeshiftScheduleDirty ? '未保存の変更があります' : '';
}

async function saveTimeshiftSchedule() {
  const btn = document.getElementById('btn-timeshift-save-schedule');
  if (!timeshiftSchedule) return;
  const emailEl = document.getElementById('ts-cron-no-email');
  const payload = {
    schedule: TS_SCHEDULE_TYPES.reduce((acc, t) => {
      acc[t] = { enabled: !!timeshiftSchedule[t].enabled, keep: timeshiftSchedule[t].keep };
      return acc;
    }, {}),
    stop_cron_emails: emailEl ? emailEl.checked : true,
  };
  btn.disabled = true;
  try {
    const resp = await fetch('/api/timeshift/schedule', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    });
    const data = await resp.json();
    if (data.success) {
      if (data.schedule) {
        timeshiftSchedule = {
          stop_cron_emails: !!data.schedule.stop_cron_emails,
          ...timeshiftSchedule,
          ...TS_SCHEDULE_TYPES.reduce((acc, t) => {
            acc[t] = data.schedule[t] || timeshiftSchedule[t];
            return acc;
          }, {}),
        };
      }
      showTimeshiftStatus(data.message || 'スケジュールを保存しました', 'success');
      renderTimeshiftSchedule();
    } else {
      showTimeshiftStatus(data.message || 'スケジュールの保存に失敗しました', 'error');
      markTimeshiftScheduleDirty();
    }
  } catch (e) {
    showTimeshiftStatus(`エラー: ${e.message}`, 'error');
    markTimeshiftScheduleDirty();
  } finally {
    btn.disabled = false;
  }
}

async function loadTimeshiftSnapshots() {
  const seq = ++tsExcludeLoadSeq;
  const listEl = document.getElementById('timeshift-snapshot-list');
  listEl.innerHTML = '<p class="muted"><span class="spinner"></span> 読み込み中...</p>';
  try {
    const resp = await fetch('/api/timeshift/snapshots');
    const data = await resp.json();
    if (seq !== tsExcludeLoadSeq) return;
    const snaps = data.snapshots || [];
    if (data.excludes && !timeshiftExcludesDirty) {
      timeshiftExcludes = [...data.excludes];
      renderTimeshiftExcludes();
    }
    if (data.schedule) {
      if (!timeshiftSchedule || !timeshiftScheduleDirty) {
        timeshiftSchedule = {
          stop_cron_emails: !!data.schedule.stop_cron_emails,
          ...TS_SCHEDULE_TYPES.reduce((acc, t) => {
            acc[t] = { enabled: !!(data.schedule[t] && data.schedule[t].enabled), keep: Number(data.schedule[t]?.keep) || 0 };
            return acc;
          }, {}),
        };
        renderTimeshiftSchedule();
      }
    }
    if (snaps.length === 0) {
      listEl.innerHTML = '<p class="muted">スナップショットはありません。</p>';
      return;
    }
    let html = '<table style="width:100%;border-collapse:collapse;font-size:0.9rem;">';
    html += '<thead><tr style="border-bottom:1px solid var(--border);text-align:left;">';
    html += '<th style="padding:0.5rem;">ID</th><th style="padding:0.5rem;">名前</th><th style="padding:0.5rem;">タグ</th><th style="padding:0.5rem;">説明</th><th style="padding:0.5rem;">容量</th><th style="padding:0.5rem;"></th></tr></thead><tbody>';
    for (const s of snaps) {
      html += `<tr style="border-bottom:1px solid var(--border);">`;
      html += `<td style="padding:0.5rem;">${escapeHtml(String(s.id))}</td>`;
      html += `<td style="padding:0.5rem;font-family:monospace;font-size:0.85rem;">${escapeHtml(s.name)}</td>`;
      html += `<td style="padding:0.5rem;">${escapeHtml(s.tags)}</td>`;
      html += `<td style="padding:0.5rem;">${escapeHtml(s.description)}</td>`;
      html += `<td style="padding:0.5rem;white-space:nowrap;font-size:0.85rem;">${escapeHtml(s.size || '-')}</td>`;
      html += `<td style="padding:0.5rem;"><button class="btn btn-primary" onclick="restoreSnapshot(${Number(s.id) || 0},'${escapeJs(s.name)}')" style="font-size:0.8rem;padding:0.25rem 0.6rem;">復元</button> <button class="btn btn-danger" onclick="deleteSnapshot(${Number(s.id) || 0},'${escapeJs(s.name)}')" style="font-size:0.8rem;padding:0.25rem 0.6rem;">削除</button></td>`;
      html += '</tr>';
    }
    html += '</tbody></table>';
    listEl.innerHTML = html;
  } catch (e) {
    listEl.innerHTML = `<p class="text-danger">一覧の取得に失敗しました: ${escapeHtml(e.message)}</p>`;
  }
}

async function createSnapshot() {
  const comment = document.getElementById('timeshift-comment').value.trim();
  if (!confirm('スナップショットを作成しますか？\n\nターミナルに切り替わって進捗を表示します')) return;
  try {
    const resp = await fetch('/api/timeshift/create', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ comment, excludes: timeshiftExcludes }),
    });
    const data = await resp.json();
    if (!data.success) {
      showTimeshiftStatus(data.message || 'スナップショット作成の開始に失敗しました', 'error');
      return;
    }
    await sendToTerminal(data.cmd, data.message);
  } catch (e) {
    showTimeshiftStatus(`エラー: ${e.message}`, 'error');
  }
}

async function restoreSnapshot(id, name) {
  if (!confirm(`スナップショット ${id} (${name}) を復元しますか？\n\n⚠️ 現在のシステムは選択したスナップショットの状態に戻ります\n⚠️ 実行したあとは再起動してください`)) return;
  try {
    const resp = await fetch('/api/timeshift/restore', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ snapshot_id: id }),
    });
    const data = await resp.json();
    if (!data.success) {
      showTimeshiftStatus('復元コマンドの生成に失敗しました', 'error');
      return;
    }
    await sendToTerminal(data.cmd, data.message);
  } catch (e) {
    showTimeshiftStatus(`エラー: ${e.message}`, 'error');
  }
}

async function deleteSnapshot(id, name) {
  if (!confirm(`スナップショット ${id} (${name}) を削除しますか？\n\n⚠️ この操作は取り消せません`)) return;
  try {
    const resp = await fetch('/api/timeshift/delete', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ snapshot_id: id }),
    });
    const data = await resp.json();
    if (data.success) {
      showTimeshiftStatus(data.message, 'success');
      loadTimeshiftSnapshots();
    } else {
      showTimeshiftStatus(data.message || '削除に失敗しました', 'error');
    }
  } catch (e) {
    showTimeshiftStatus(`エラー: ${e.message}`, 'error');
  }
}

function showTimeshiftStatus(msg, type) {
  const el = document.getElementById('timeshift-status-msg');
  el.textContent = msg;
  el.className = `status-msg show ${type}`;
  clearTimeout(el._timer);
  el._timer = setTimeout(() => { el.className = 'status-msg'; }, 6000);
}

// --- Apps / Settings ---
const APPS_INSTALL_DEFS = [
  { key: 'chrome', label: 'Google Chrome', desc: '公式 .deb パッケージを取得してインストール' },
  { key: 'edge', label: 'Microsoft Edge', desc: '公式 .deb パッケージを取得してインストール' },
  { key: 'thunderbird', label: 'Thunderbird', desc: 'thunderbird + 日本語 language pack' },
  { key: 'libreoffice', label: 'LibreOffice', desc: 'libreoffice (メタ) + 日本語 pack / help / gtk3 / fonts-noto-cjk' },
  { key: 'vlc', label: 'VLC', desc: 'VLC メディアプレイヤー' },
  { key: 'ssh', label: 'SSH', desc: 'openssh-server を導入し sshd を有効化・起動' },
  { key: 'spice_vdagent', label: 'spice-vdagent', desc: 'VMゲスト用エージェント (VNC/SPICEのクリップボード同期・解像度追従)' },
];

async function loadAppsPage() {
  await loadDesktopEnvironment();
  await loadAppsStatus();
  await loadAppsShortcuts();
  await loadAppsPanel2();
  await loadVentoyUI();
  await loadSpeedtestStatus();
  await loadNoBlank();
  await loadLidSwitch();
  await loadEmptyKeyring();
  await loadBootLog();
  await loadSuspendLock();
  await loadLidSuspend();
  await loadBingWallpaper();
  await loadSecuritySettings();
}

// --- AIブラウザページ (OpenCode Desktop) ---
async function loadAiBrowserPage() {
  await loadOpenCodeDesktopMinimize();
  await loadAiBrowserStatus();
}

// --- 設定: セキュリティ (SSH) ---
const SECURITY_BUTTON_IDS = [
  'btn-security-ssh-tailnet', 'btn-security-ssh-disable',
];

function securitySetButtonsDisabled(disabled) {
  SECURITY_BUTTON_IDS.forEach(id => {
    const el = document.getElementById(id);
    if (el) el.disabled = disabled;
  });
}

async function loadSecuritySettings() {
  const tailnetBadge = document.getElementById('security-ssh-tailnet-badge');
  if (!tailnetBadge) return;
  const badges = [
    'security-ssh-tailnet-badge', 'security-ssh-disable-badge',
  ];
  const details = [
    'security-ssh-tailnet-detail', 'security-ssh-disable-detail',
  ];
  badges.forEach(id => {
    const el = document.getElementById(id);
    if (el) el.innerHTML = '<span class="badge badge-other">確認中...</span>';
  });
  details.forEach(id => {
    const el = document.getElementById(id);
    if (el) el.textContent = '';
  });
  try {
    const resp = await fetch('/api/system/security');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderSecuritySettings(data);
  } catch (e) {
    badges.forEach(id => {
      const el = document.getElementById(id);
      if (el) el.innerHTML = '<span class="badge badge-other">不明</span>';
    });
    const statusEl = document.getElementById('security-ssh-tailnet-status');
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderSecuritySettings(data) {
  const ssh = data.ssh || {};
  const sshActive = ssh.active === true;
  const fw = ssh.firewall;
  const fwLabels = { anywhere: 'Anywhere', tailnet: 'Tailnet内限定', none: '許可なし' };
  const fwLabel = data.ufw_ok === false ? '確認不可' : (fwLabels[fw] || '不明');
  const socketLabel = ssh.socket_active ? 'active' : 'inactive';
  const fwState = data.ufw_ok === false ? '未導入' : (data.ufw_active === true ? '有効' : '無効');
  const sshDetail = `ssh: ${ssh.active ? 'active' : 'inactive'} / ssh.socket: ${socketLabel} / 自動起動: ${ssh.enabled ? 'enabled' : 'disabled'} / UFW: ${fwState} (${fwLabel})`;

  const tailnetBadge = document.getElementById('security-ssh-tailnet-badge');
  if (tailnetBadge) {
    if (!sshActive) {
      tailnetBadge.innerHTML = '<span class="badge badge-inactive">SSH無効</span>';
    } else if (fw === 'tailnet') {
      tailnetBadge.innerHTML = '<span class="badge badge-active">Tailnet内限定</span>';
    } else if (fw === 'anywhere') {
      tailnetBadge.innerHTML = '<span class="badge badge-warn">Anywhere許可</span>';
    } else {
      tailnetBadge.innerHTML = '<span class="badge badge-other">許可なし</span>';
    }
  }
  const tailnetDetail = document.getElementById('security-ssh-tailnet-detail');
  if (tailnetDetail) tailnetDetail.textContent = sshDetail;

  const sshDisableBadge = document.getElementById('security-ssh-disable-badge');
  if (sshDisableBadge) {
    sshDisableBadge.innerHTML = sshActive
      ? '<span class="badge badge-active">有効</span>'
      : '<span class="badge badge-other">無効</span>';
  }
  const sshDisableDetail = document.getElementById('security-ssh-disable-detail');
  if (sshDisableDetail) sshDisableDetail.textContent = sshDetail;
}

async function runSecurityAction(url, options, statusId, fallback, confirmMessage, busyMessage) {
  if (confirmMessage && !confirm(confirmMessage)) return false;
  const statusEl = document.getElementById(statusId);
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> ' + (busyMessage || '設定を適用中...');
  }
  securitySetButtonsDisabled(true);
  try {
    const resp = await fetch(url, options);
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || fallback;
    }
    showStatus(data.message || fallback, data.success ? 'success' : 'error');
    if (data.success) await loadSecuritySettings();
    return !!data.success;
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
    return false;
  } finally {
    securitySetButtonsDisabled(false);
  }
}

async function setSshTailnetOnly() {
  return runSecurityAction(
    '/api/system/security/ssh-tailnet', { method: 'POST' },
    'security-ssh-tailnet-status', 'SSH を Tailnet 内限定に変更しました。',
    'SSH (22) を Tailnet 内限定に変更しますか？\n\nLAN 側からの SSH 新規接続はできなくなります。Tailscale 経由の SSH は引き続き利用できます。',
    'UFW ルールを変更中...'
  );
}

async function disableSsh() {
  return runSecurityAction(
    '/api/system/security/ssh-disable', { method: 'POST' },
    'security-ssh-disable-status', 'SSH を無効化しました。',
    'SSH を完全に無効化しますか？\n\nssh.service と ssh.socket を停止・自動起動無効化・マスクし、UFW が導入されていれば SSH 許可ルールも削除します。22 番ポートの待受も解除されます。元に戻すには「アプリのインストール」の SSH を実行してください (アンマスクと再有効化を行います)。',
    'SSH を無効化中...'
  );
}

// --- Bing壁紙 (cron + スクリプト) ---
async function loadBingWallpaper() {
  const el = document.getElementById('bing-wall-badge');
  const detail = document.getElementById('bing-wall-detail');
  if (!el) return;
  try {
    const resp = await fetch('/api/apps/bing-wallpaper');
    const data = await resp.json();
    const lines = [];
    lines.push(data.img_exists
      ? `壁紙: ${data.img_title || '(タイトル不明)'}${data.img_mtime ? ` / 取得: ${data.img_mtime}` : ''}`
      : '壁紙: 未取得 (「今すぐ取得」で取得できます)');
    if (data.current_uri) lines.push(`設定中: ${data.current_uri}`);
    if (data.img_copyright) lines.push(`© ${data.img_copyright}`);
    lines.push(`cron: ${data.enabled ? '登録済み (/etc/cron.d/bing-wallpaper)' : '未登録'}`);
    if (data.enabled) lines.push('取得: ログイン時・毎日 07:30 と PC 起動時 (本日分が未取得の場合)');
    detail.innerHTML = lines.map(escapeHtml).join('<br>');
    el.innerHTML = data.enabled
      ? '<span class="badge badge-active">有効</span>'
      : '<span class="badge badge-other">無効</span>';
  } catch (e) {
    el.innerHTML = '<span class="badge badge-other">状態不明</span>';
    detail.innerHTML = `状態取得エラー: ${escapeHtml(e.message)}`;
  }
}

async function setBingWallpaper(enable) {
  const el = document.getElementById('bing-wall-badge');
  const detail = document.getElementById('bing-wall-detail');
  const statusEl = document.getElementById('bing-wall-status');
  const btns = ['btn-bing-wall-enable', 'btn-bing-wall-disable', 'btn-bing-wall-run'].map(id => document.getElementById(id)).filter(Boolean);
  btns.forEach(b => b.disabled = true);
  el.innerHTML = '<span class="badge badge-other">更新中...</span>';
  try {
    const resp = await fetch('/api/apps/bing-wallpaper', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enable }),
    });
    const data = await resp.json();
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    showStatus(data.message || '更新しました', data.success ? 'success' : 'error');
    if (detail) detail.textContent = data.detail || '';
    el.innerHTML = data.enabled
      ? '<span class="badge badge-active">有効</span>'
      : '<span class="badge badge-other">無効</span>';
    statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
    statusEl.textContent = data.message || '';
    clearTimeout(statusEl._timer);
    statusEl._timer = setTimeout(() => { statusEl.className = 'status-msg'; }, 6000);
  } catch (e) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  } finally {
    btns.forEach(b => b.disabled = false);
  }
}

async function runBingWallpaperToday() {
  const btn = document.getElementById('btn-bing-wall-run');
  const statusEl = document.getElementById('bing-wall-status');
  btn.disabled = true;
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> Bing から画像を取得中... (数十秒かかる場合があります)';
  try {
    const resp = await fetch('/api/apps/bing-wallpaper/run', { method: 'POST' });
    const data = await resp.json();
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    const out = data.message || '';
    const type = data.success ? 'success' : 'error';
    statusEl.className = `status-msg show ${type}`;
    statusEl.textContent = out;
    clearTimeout(statusEl._timer);
    statusEl._timer = setTimeout(() => { statusEl.className = 'status-msg'; }, 8000);
    showStatus(out, type);
    loadBingWallpaper();
  } catch (e) {
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  } finally {
    btn.disabled = false;
  }
}

// --- アプリのインストール ---
async function loadAppsStatus() {
  const listEl = document.getElementById('apps-install-list');
  const statusEl = document.getElementById('apps-status-msg');
  listEl.innerHTML = '<p class="muted"><span class="spinner"></span> 導入状態を確認中...</p>';
  try {
    const resp = await fetch('/api/apps/status');
    const data = await resp.json();
    const apps = data.apps || {};
    listEl.innerHTML = APPS_INSTALL_DEFS.map(def => {
      const st = apps[def.key] || {};
      const badge = st.installed
        ? '<span class="badge badge-active">導入済み</span>'
        : '<span class="badge badge-other">未導入</span>';
      return `
        <div style="display:flex;gap:0.6rem;align-items:flex-start;padding:0.45rem 0;border-bottom:1px solid var(--border);">
          <input type="checkbox" class="apps-install-check" value="${def.key}" style="margin-top:0.25rem;">
          <div style="flex:1;">
            <div style="display:flex;align-items:center;gap:0.5rem;">
              <span style="font-weight:600;">${escapeHtml(def.label)}</span>${badge}
            </div>
            <div class="muted" style="font-size:0.78rem;">${escapeHtml(def.desc)}${st.detail ? ` — <span style="font-family:monospace;">${escapeHtml(st.detail)}</span>` : ''}</div>
          </div>
        </div>`;
    }).join('');
    statusEl.className = 'status-msg';
    statusEl.textContent = '';
  } catch (e) {
    listEl.innerHTML = '';
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `状態取得エラー: ${e.message}`;
  }
}

const CHROME_DEB_URL = "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb";
const EDGE_GPG_KEY = "https://packages.microsoft.com/keys/microsoft.asc";
const EDGE_REPO_LIST = "deb [arch=amd64 signed-by=/usr/share/keyrings/microsoft-edge.gpg] https://packages.microsoft.com/repos/edge/ stable main";

function buildAppInstallScript(keys) {
  const cmds = {
    chrome: [
      "echo '==> Google Chrome をインストールします'",
      `curl -fsSL '${CHROME_DEB_URL}' -o /tmp/google-chrome-stable.deb && sudo apt-get install -y /tmp/google-chrome-stable.deb`
    ],
    edge: [
      "echo '==> Microsoft Edge をインストールします'",
      `curl -fsSL '${EDGE_GPG_KEY}' | gpg --dearmor --yes -o /tmp/microsoft-edge.gpg && sudo install -m 0644 /tmp/microsoft-edge.gpg /usr/share/keyrings/microsoft-edge.gpg && echo '${EDGE_REPO_LIST}' | sudo tee /etc/apt/sources.list.d/microsoft-edge.list >/dev/null && sudo apt-get update && sudo apt-get install -y microsoft-edge-stable`
    ],
    thunderbird: [
      "echo '==> Thunderbird をインストールします'",
      "sudo apt-get install -y thunderbird && (sudo apt-get install -y thunderbird-l10n-ja || sudo apt-get install -y thunderbird-locale-ja || true)"
    ],
    libreoffice: [
      "echo '==> LibreOffice をインストールします'",
      "sudo apt-get install -y libreoffice libreoffice-l10n-ja libreoffice-help-ja libreoffice-gtk3 fonts-noto-cjk"
    ],
    vlc: [
      "echo '==> VLC をインストールします'",
      "sudo apt-get install -y vlc"
    ],
    ssh: [
      "echo '==> SSH を設定します'",
      "sudo apt-get install -y openssh-server && sudo systemctl unmask ssh ssh.socket && sudo systemctl enable --now ssh"
    ],
    spice_vdagent: [
      "echo '==> spice-vdagent をインストールします'",
      "sudo apt-get install -y spice-vdagent && (sudo systemctl enable --now spice-vdagentd || true)"
    ],
    bing_wall: [
      "echo '==> Bing壁紙 (bing-wallpaper.sh + cron) をインストールします'",
      "sudo install -m 0755 \"$HOME/workspace/debianui/debianui-main/bing-wallpaper.sh\" /usr/local/bin/bing-wallpaper && curl -s -X POST -H 'Content-Type: application/json' -d '{\"enable\":true}' http://127.0.0.1:3355/api/apps/bing-wallpaper"
    ],
  };

  const lines = [
    '#!/bin/bash',
    'set -u',
    'overall=0',
    `echo "=== debian-UI アプリインストール開始: $(date) ==="`,
    '',
  ];
  for (const key of keys) {
    const label = (APPS_INSTALL_DEFS.find(d => d.key === key) || {}).label || key;
    const steps = cmds[key];
    if (!steps) continue;
    lines.push(`echo ""`);
    lines.push(`echo "----- ${label} -----"`);
    lines.push('(');
    for (const s of steps) lines.push(`  ${s}`);
    lines.push(')');
    lines.push('rc=$?');
    lines.push(`if [ $rc -eq 0 ]; then echo "[OK] ${label}"; else echo "[NG] ${label} (exit=$rc)"; overall=1; fi`);
  }
  lines.push('');
  lines.push(`echo ""`);
  lines.push(`echo "=== 完了: $(date) ==="`);
  lines.push('if [ $overall -eq 0 ]; then echo "結果: すべて成功しました"; else echo "結果: 一部失敗しました（上のログを確認してください）"; fi');
  lines.push('echo "このウィンドウのアプリ一覧を更新するには「アプリ/設定」タブを再読み込みしてください。"');
  lines.push('exit $overall');
  return lines.join('\n');
}

async function installSelectedApps() {
  const checks = Array.from(document.querySelectorAll('.apps-install-check:checked'));
  if (checks.length === 0) {
    showStatus('インストールするアプリを選択してください', 'error');
    return;
  }
  const keys = checks.map(c => c.value);
  const labels = keys.map(k => (APPS_INSTALL_DEFS.find(d => d.key === k) || {}).label || k).join(', ');
  if (!confirm(`以下のアプリをターミナルでインストールしますか？\n\n${labels}\n\n時間がかかる場合があります (Chrome / Edge のダウンロード等)。ターミナルに移行して進捗を表示します。`)) return;
  const statusEl = document.getElementById('apps-install-status');
  statusEl.className = 'status-msg show info';
  statusEl.textContent = 'ターミナルに移行してインストールを開始します。進捗はターミナルで確認できます。完了後「アプリ/設定」タブを再読み込みしてください。';

  const script = buildAppInstallScript(keys);
  const b64 = btoa(unescape(encodeURIComponent(script)));
  const cmd = `printf '%s' '${b64}' | base64 -d > /tmp/debianui-app-install.sh && bash /tmp/debianui-app-install.sh; rm -f /tmp/debianui-app-install.sh`;
  sendToTerminal(cmd, 'ターミナルでアプリのインストールを開始します');
}

// --- デスクトップ環境 (Xfce + LightDM + 日本語入力ほか) ---
async function loadDesktopEnvironment() {
  const badgeEl = document.getElementById('desktop-env-badge');
  const detailEl = document.getElementById('desktop-env-detail');
  if (!badgeEl) return;
  try {
    const resp = await fetch('/api/apps/desktop/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    const yn = (v) => v ? '導入済み' : '未導入';
    const lines = [
      `Xfce: ${yn(data.xfce)} / LightDM: ${yn(data.lightdm)}${data.lightdm ? ` (サービス: ${data.lightdm_enabled ? '有効' : '無効'})` : ''}`,
      `日本語入力 (fcitx5 / Mozc): ${yn(data.japanese_input)} / ターミナル (xfce4-terminal): ${yn(data.terminal)}`,
      `電源管理 (polkitd / pkexec): ${yn(data.power_management)} / ごみ箱 (gvfs): ${yn(data.trash)}`,
      `GRUB 待機時間: ${data.grub_timeout === null || data.grub_timeout === undefined ? '未設定' : `${data.grub_timeout} 秒`}`,
      `自動ログイン: ${data.autologin_user ? `${data.autologin_user} で設定済み` : '未設定'} / 主ユーザー: ${data.primary_user || '-'}`,
      `起動ターゲット: ${data.default_target_graphical ? 'graphical.target' : 'その他 (非グラフィカル)'}`,
    ];
    if (detailEl) detailEl.innerHTML = lines.map(escapeHtml).join('<br>');
    badgeEl.innerHTML = data.installed
      ? '<span class="badge badge-active">導入済み</span>'
      : '<span class="badge badge-other">未導入</span>';
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">状態不明</span>';
    if (detailEl) detailEl.innerHTML = `状態取得エラー: ${escapeHtml(e.message)}`;
  }
}

function buildDesktopEnvInstallScript() {
  // 参考: hirogura.com/post/79878「最小限のデスクトップと日本語入力を追加」+「自動ログイン」
  const lines = [
    '#!/bin/bash',
    'set -u',
    'overall=0',
    'PRIMARY_USER="$(id -un)"',
    'step() { echo ""; echo "----- $1 -----"; }',
    'run() { "$@"; rc=$?; if [ $rc -ne 0 ]; then echo "[失敗] exit=$rc: $*"; overall=1; fi; return $rc; }',
    'echo "=== debian-UI デスクトップ環境インストール開始: $(date) ==="',
    'echo "対象ユーザー (自動ログイン): $PRIMARY_USER"',
    '',
    'step "パッケージリスト更新"',
    'run sudo apt-get update',
    '',
    'step "Xfce / LightDM / 日本語入力のインストール (--no-install-recommends)"',
    'run sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends xfce4 xfdesktop4 desktop-base lightdm lightdm-gtk-greeter xserver-xorg-core xserver-xorg-input-libinput xserver-xorg-video-fbdev dbus-x11 fonts-noto-cjk fonts-noto-core fcitx5 fcitx5-mozc fcitx5-config-qt im-config',
    'run sudo systemctl set-default graphical.target',
    'run sudo systemctl enable lightdm',
    '',
    'step "日本語入力を既定にする (fcitx5)"',
    'im-config -n fcitx5 || true',
    '',
    'step "日本語入力をインライン表示にする (fcitx5 XIM On The Spot)"',
    '# Chrome 等の XIM アプリで変換中の文字が入力欄の外に出るため、On The Spot を有効化する',
    'run mkdir -p "$HOME/.config/fcitx5/conf"',
    'if grep -q "^UseOnTheSpot=" "$HOME/.config/fcitx5/conf/xim.conf" 2>/dev/null; then sed -i "s/^UseOnTheSpot=.*/UseOnTheSpot=True/" "$HOME/.config/fcitx5/conf/xim.conf"; else echo "UseOnTheSpot=True" >> "$HOME/.config/fcitx5/conf/xim.conf"; fi',
    'if grep -q "^UseOnTheSpot=True" "$HOME/.config/fcitx5/conf/xim.conf" 2>/dev/null; then echo "[OK] インライン入力 (UseOnTheSpot=True)"; else echo "[失敗] インライン入力設定を確認してください"; overall=1; fi',
    '',
    'step "フォント描画を Ubuntu 並みに調整 (fontconfig)"',
    '# Debian 既定の hintslight だと字形がピクセル格子に寄せられて細く長体っぽく見えるため、',
    '# Ubuntu と同じ hintnone + サブピクセル rgb にする。既存設定がある場合は上書きしない。',
    'run mkdir -p "$HOME/.config/fontconfig"',
    'if [ -f "$HOME/.config/fontconfig/fonts.conf" ]; then echo "[SKIP] ~/.config/fontconfig/fonts.conf が既にあるため上書きしません"; else cat > "$HOME/.config/fontconfig/fonts.conf" <<\'FONTCONFIG_EOF\'',
    '<?xml version="1.0"?>',
    '<!DOCTYPE fontconfig SYSTEM "fonts.dtd">',
    '<fontconfig>',
    '  <!-- Ubuntu並みの見た目にするための調整 (debian-UI デスクトップ環境導入) -->',
    '  <!-- ubuntu側は hintnone。hintslight だと字形がピクセル格子に寄せられて長体っぽくなる -->',
    '  <match target="pattern">',
    '    <edit name="rgba" mode="assign"><const>rgb</const></edit>',
    '    <edit name="hinting" mode="assign"><bool>true</bool></edit>',
    '    <edit name="hintstyle" mode="assign"><const>hintnone</const></edit>',
    '    <edit name="antialias" mode="assign"><bool>true</bool></edit>',
    '    <edit name="lcdfilter" mode="assign"><const>lcddefault</const></edit>',
    '  </match>',
    '  <!-- 欧文は Noto Sans、日本語は Noto Sans CJK JP を優先 (Ubuntuの並びに寄せる) -->',
    '  <alias>',
    '    <family>sans-serif</family>',
    '    <prefer>',
    '      <family>Noto Sans</family>',
    '      <family>Noto Sans CJK JP</family>',
    '    </prefer>',
    '  </alias>',
    '  <alias>',
    '    <family>serif</family>',
    '    <prefer>',
    '      <family>Noto Serif</family>',
    '      <family>Noto Serif CJK JP</family>',
    '    </prefer>',
    '  </alias>',
    '  <alias>',
    '    <family>monospace</family>',
    '    <prefer>',
    '      <family>Noto Sans Mono</family>',
    '      <family>Noto Sans Mono CJK JP</family>',
    '    </prefer>',
    '  </alias>',
    '</fontconfig>',
    'FONTCONFIG_EOF',
    'fi',
    'fc-cache -f >/dev/null 2>&1 || true',
    'if grep -q "hintnone" "$HOME/.config/fontconfig/fonts.conf" 2>/dev/null; then echo "[OK] フォント描画調整 (hintnone)"; else echo "[確認] 既存の fonts.conf を使います"; fi',
    '',
    'step "電源管理 (polkitd / pkexec)"',
    'run sudo apt-get install -y polkitd pkexec',
    '',
    'step "ターミナル (xfce4-terminal)"',
    'run sudo apt-get install -y xfce4-terminal',
    'if [ -x /usr/bin/xfce4-terminal.wrapper ]; then sudo update-alternatives --set x-terminal-emulator /usr/bin/xfce4-terminal.wrapper || true; fi',
    '',
    'step "GRUB 待機時間 1 秒"',
    "if sudo grep -q '^GRUB_TIMEOUT=' /etc/default/grub 2>/dev/null; then sudo sed -i 's/^GRUB_TIMEOUT=.*/GRUB_TIMEOUT=1/' /etc/default/grub; else echo 'GRUB_TIMEOUT=1' | sudo tee -a /etc/default/grub >/dev/null; fi",
    'run sudo update-grub',
    '',
    'step "ごみ箱 (gvfs / thunar-volman)"',
    'run sudo apt-get install -y gvfs thunar-volman',
    '',
    'step "自動ログイン (LightDM / $PRIMARY_USER)"',
    'run sudo mkdir -p /etc/lightdm/lightdm.conf.d',
    "printf '[Seat:*]\\nautologin-user=%s\\nautologin-user-timeout=0\\n' \"$PRIMARY_USER\" | sudo tee /etc/lightdm/lightdm.conf.d/20-autologin.conf >/dev/null",
    'run sudo groupadd -f autologin',
    'run sudo usermod -aG autologin "$PRIMARY_USER"',
    'if grep -q "^autologin-user=$PRIMARY_USER" /etc/lightdm/lightdm.conf.d/20-autologin.conf 2>/dev/null; then echo "[OK] 自動ログイン設定"; else echo "[失敗] 自動ログイン設定ファイルを確認してください"; overall=1; fi',
    '',
    'echo ""',
    'if [ $overall -eq 0 ]; then',
    '  echo "=== 完了: $(date) ==="',
    '  echo "再起動します..."',
    '  sudo reboot',
    'else',
    '  echo "=== 一部失敗しました。再起動はしません (上のログを確認してください) ==="',
    'fi',
    'exit $overall',
  ];
  return lines.join('\n');
}

async function installDesktopEnvironment() {
  const statusEl = document.getElementById('desktop-env-status');
  const btn = document.getElementById('btn-desktop-env-install');
  if (!confirm('デスクトップ環境をインストールしますか？\n\n・Xfce + LightDM、日本語フォント / fcitx5 (Mozc)\n・電源管理 (polkitd / pkexec)、xfce4-terminal\n・GRUB 待機時間 1 秒、ごみ箱 (gvfs)\n・主ユーザーでの自動ログイン (LightDM)\n\nターミナルに移行して実行します。成功した場合はそのまま再起動します (ブラウザとの接続は切断されます)。')) return;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.textContent = 'ターミナルに移行してインストールを開始します。進捗はターミナルで確認できます。';
  }
  if (btn) btn.disabled = true;
  const script = buildDesktopEnvInstallScript();
  const b64 = btoa(unescape(encodeURIComponent(script)));
  const cmd = `printf '%s' '${b64}' | base64 -d > /tmp/debianui-desktop-install.sh && bash /tmp/debianui-desktop-install.sh; rm -f /tmp/debianui-desktop-install.sh`;
  sendToTerminal(cmd, 'ターミナルでデスクトップ環境のインストールを開始します');
  setTimeout(() => { if (btn) btn.disabled = false; }, 3000);
}

// --- Debian-Xfceでインストールした場合 (日本語入力ほか) ---
// 参考: hirogura.com/post/80137#hg-toc-2「日本語入力」
function buildDebianXfceSetupScript() {
  const lines = [
    '#!/bin/bash',
    'set -u',
    'overall=0',
    'if [ "$(id -u)" -eq 0 ]; then echo "[中止] 一般ユーザーで実行してください (root では実行しません)"; exit 1; fi',
    'step() { echo ""; echo "----- $1 -----"; }',
    'run() { "$@"; rc=$?; if [ $rc -ne 0 ]; then echo "[失敗] exit=$rc: $*"; overall=1; fi; return $rc; }',
    'echo "=== debian-UI Debian-Xfce セットアップ開始: $(date) ==="',
    '',
    'step "パッケージリスト更新"',
    'run sudo apt-get update',
    '',
    'step "日本語フォント / fcitx5 (Mozc) / キーボード設定のインストール"',
    'run sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends fonts-noto-cjk fonts-noto-core fcitx5 fcitx5-mozc fcitx5-config-qt im-config keyboard-configuration console-setup',
    '',
    'step "日本語キーボード (jp106 / jp) の設定"',
    "printf 'XKBMODEL=\"jp106\"\\nXKBLAYOUT=\"jp\"\\nXKBVARIANT=\"\"\\nXKBOPTIONS=\"\"\\nBACKSPACE=\"guess\"\\n' | sudo tee /etc/default/keyboard >/dev/null",
    'run sudo setupcon --save-only',
    'run sudo update-initramfs -u',
    'run sudo udevadm trigger --subsystem-match=input --action=change',
    'if [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] && command -v xfconf-query >/dev/null 2>&1; then xfconf-query -c keyboard-layout -p /Default/XkbDisable -n -t bool -s true || true; fi',
    '',
    'step "日本語入力を既定にする (fcitx5 / Mozc)"',
    'im-config -n fcitx5 || true',
    'pkill -x fcitx5 || true',
    'run mkdir -p "$HOME/.config/fcitx5/conf"',
    "cat > \"$HOME/.config/fcitx5/profile\" <<'FCITX5_PROFILE_EOF'",
    '[Groups/0]',
    'Name=Default',
    'Default Layout=jp',
    'DefaultIM=mozc',
    '',
    '[Groups/0/Items/0]',
    'Name=keyboard-jp',
    'Layout=',
    '',
    '[Groups/0/Items/1]',
    'Name=mozc',
    'Layout=',
    '',
    '[GroupOrder]',
    '0=Default',
    'FCITX5_PROFILE_EOF',
    'if grep -q "^UseOnTheSpot=" "$HOME/.config/fcitx5/conf/xim.conf" 2>/dev/null; then sed -i "s/^UseOnTheSpot=.*/UseOnTheSpot=True/" "$HOME/.config/fcitx5/conf/xim.conf"; else echo "UseOnTheSpot=True" >> "$HOME/.config/fcitx5/conf/xim.conf"; fi',
    '',
    'step "フォント描画を Ubuntu 並みに調整 (fontconfig)"',
    'run mkdir -p "$HOME/.config/fontconfig"',
    'if [ -f "$HOME/.config/fontconfig/fonts.conf" ]; then echo "[SKIP] ~/.config/fontconfig/fonts.conf が既にあるため上書きしません"; else cat > "$HOME/.config/fontconfig/fonts.conf" <<\'FONTCONFIG_EOF\'',
    '<?xml version="1.0"?>',
    '<!DOCTYPE fontconfig SYSTEM "fonts.dtd">',
    '<fontconfig>',
    '  <!-- Ubuntu並みの見た目にするための調整 (debian-UI) -->',
    '  <match target="pattern">',
    '    <edit name="rgba" mode="assign"><const>rgb</const></edit>',
    '    <edit name="hinting" mode="assign"><bool>true</bool></edit>',
    '    <edit name="hintstyle" mode="assign"><const>hintnone</const></edit>',
    '    <edit name="antialias" mode="assign"><bool>true</bool></edit>',
    '    <edit name="lcdfilter" mode="assign"><const>lcddefault</const></edit>',
    '  </match>',
    '  <alias>',
    '    <family>sans-serif</family>',
    '    <prefer>',
    '      <family>Noto Sans</family>',
    '      <family>Noto Sans CJK JP</family>',
    '    </prefer>',
    '  </alias>',
    '  <alias>',
    '    <family>serif</family>',
    '    <prefer>',
    '      <family>Noto Serif</family>',
    '      <family>Noto Serif CJK JP</family>',
    '    </prefer>',
    '  </alias>',
    '  <alias>',
    '    <family>monospace</family>',
    '    <prefer>',
    '      <family>Noto Sans Mono</family>',
    '      <family>Noto Sans Mono CJK JP</family>',
    '    </prefer>',
    '  </alias>',
    '</fontconfig>',
    'FONTCONFIG_EOF',
    'fi',
    'fc-cache -f >/dev/null 2>&1 || true',
    '',
    'step "GRUB 待機時間 1 秒"',
    "if sudo grep -q '^GRUB_TIMEOUT=' /etc/default/grub 2>/dev/null; then sudo sed -i 's/^GRUB_TIMEOUT=.*/GRUB_TIMEOUT=1/' /etc/default/grub; else echo 'GRUB_TIMEOUT=1' | sudo tee -a /etc/default/grub >/dev/null; fi",
    'run sudo update-grub',
    '',
    'step "キーリング (gnome-keyring / seahorse)"',
    'run sudo apt-get install -y gnome-keyring seahorse',
    '',
    'step "音量プラグイン (xfce4-pulseaudio-plugin / pavucontrol / pipewire-audio)"',
    'run sudo apt-get install -y xfce4-pulseaudio-plugin pavucontrol pipewire-audio',
    'if [ -n "${DISPLAY:-}" ] && [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then',
    '  if xfconf-query -c xfce4-panel -p /plugins -l -v 2>/dev/null | grep -q "[[:space:]]pulseaudio$"; then',
    '    echo "[SKIP] pulseaudio プラグインは追加済みです"',
    '  else',
    '    max_id="$(xfconf-query -c xfce4-panel -p /plugins -l 2>/dev/null | sed -n \'s|^/plugins/plugin-\\([0-9][0-9]*\\)$|\\1|p\' | sort -n | tail -n 1)"',
    '    new_id=$(( ${max_id:-0} + 1 ))',
    '    ids=()',
    '    while IFS= read -r line; do case "$line" in \'\'|*[!0-9]*) ;; *) ids+=("$line") ;; esac; done <<EOF_IDS',
    '$(xfconf-query -c xfce4-panel -p /panels/panel-1/plugin-ids 2>/dev/null)',
    'EOF_IDS',
    '    if [ "${#ids[@]}" -eq 0 ]; then',
    '      echo "[失敗] パネル1のプラグイン構成を取得できませんでした"; overall=1',
    '    else',
    '      new_ids=(); inserted=0',
    '      for id in "${ids[@]}"; do',
    '        if [ $inserted -eq 0 ] && [ "$(xfconf-query -c xfce4-panel -p "/plugins/plugin-$id" 2>/dev/null)" = "clock" ]; then new_ids+=("$new_id"); inserted=1; fi',
    '        new_ids+=("$id")',
    '      done',
    '      if [ $inserted -eq 0 ]; then new_ids+=("$new_id"); fi',
    '      run xfconf-query -c xfce4-panel -p "/plugins/plugin-$new_id" -n -t string -s pulseaudio',
    '      args=(); for id in "${new_ids[@]}"; do args+=(-t int -s "$id"); done',
    '      run xfconf-query -c xfce4-panel -p /panels/panel-1/plugin-ids --force-array "${args[@]}"',
    '      xfce4-panel -r || true',
    '    fi',
    '  fi',
    'else',
    '  echo "[案内] Xfce にログインしていないためパネルへの追加は行いません。ログイン後にもう一度実行してください"',
    'fi',
    '',
    'step "ターミナルの貼り付け確認を無効化"',
    'if [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] && command -v xfconf-query >/dev/null 2>&1; then xfconf-query -c xfce4-terminal -p /misc-show-unsafe-paste-dialog -n -t bool -s false || true; fi',
    '',
    'echo ""',
    'if [ $overall -eq 0 ]; then',
    '  echo "=== 完了しました。再起動してください: sudo reboot ==="',
    'else',
    '  echo "=== 一部失敗しました (上のログを確認してください) ==="',
    'fi',
    'exit $overall',
  ];
  return lines.join('\n');
}

async function installDebianXfceSetup() {
  const statusEl = document.getElementById('debian-xfce-status');
  const btn = document.getElementById('btn-debian-xfce-setup');
  if (!confirm('Debian-Xfce 向けセットアップを実行しますか？\n\n・日本語入力 (fcitx5 / Mozc・日本語キーボード・インライン入力)\n・フォント描画調整、GRUB 待機時間 1 秒\n・gnome-keyring / seahorse、音量プラグイン (パネル1へ追加)\n・ターミナルの貼り付け確認無効化\n\nターミナルに移行して実行します。完了後は手動で再起動してください。')) return;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.textContent = 'ターミナルに移行して実行を開始します。進捗はターミナルで確認できます。';
  }
  if (btn) btn.disabled = true;
  const script = buildDebianXfceSetupScript();
  const b64 = btoa(unescape(encodeURIComponent(script)));
  const cmd = `printf '%s' '${b64}' | base64 -d > /tmp/debianui-debian-xfce-setup.sh && bash /tmp/debianui-debian-xfce-setup.sh; rm -f /tmp/debianui-debian-xfce-setup.sh`;
  sendToTerminal(cmd, 'ターミナルで Debian-Xfce セットアップを開始します');
  setTimeout(() => { if (btn) btn.disabled = false; }, 3000);
}

// --- デスクトップショートカット ---
async function loadAppsShortcuts() {
  const listEl = document.getElementById('apps-shortcut-list');
  const statusEl = document.getElementById('apps-shortcut-status');
  listEl.innerHTML = '<p class="muted"><span class="spinner"></span> ショートカット情報を取得中...</p>';
  try {
    const resp = await fetch('/api/apps/shortcuts');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    const items = data.shortcuts || [];
    if (data.desktop_dir) {
      listEl.innerHTML = `<p class="muted" style="margin-bottom:0.5rem;">保存先: <code>${escapeHtml(data.desktop_dir)}</code></p>` +
        items.map(it => {
          const badge = it.created
            ? '<span class="badge badge-active">作成済み</span>'
            : it.source_found
              ? '<span class="badge badge-other">未作成</span>'
              : '<span class="badge badge-warn">アプリ未導入</span>';
          const disabled = it.source_found ? '' : 'disabled';
          return `
            <div style="display:flex;gap:0.6rem;align-items:center;padding:0.35rem 0;border-bottom:1px solid var(--border);">
              <input type="checkbox" class="apps-shortcut-check" value="${escapeHtml(it.key)}" ${disabled}>
              <span style="flex:1;">${escapeHtml(it.label)}</span>${badge}
            </div>`;
        }).join('');
    }
    statusEl.className = 'status-msg';
    statusEl.textContent = '';
  } catch (e) {
    listEl.innerHTML = '';
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `ショートカット情報取得エラー: ${e.message}`;
  }
}

async function createSelectedShortcuts() {
  const checks = Array.from(document.querySelectorAll('.apps-shortcut-check:checked'));
  if (checks.length === 0) {
    showStatus('作成するショートカットを選択してください', 'error');
    return;
  }
  const keys = checks.map(c => c.value);
  const statusEl = document.getElementById('apps-shortcut-status');
  const btn = document.getElementById('btn-apps-shortcut');
  btn.disabled = true;
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> ショートカットを作成中...';
  try {
    const resp = await fetch('/api/apps/shortcuts', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ shortcuts: keys }),
    });
    const data = await resp.json().catch(() => ({}));
    btn.disabled = false;
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
    statusEl.textContent = data.message || '';
    showStatus(data.message || 'ショートカットを作成しました', data.success ? 'success' : 'error');
    loadAppsShortcuts();
  } catch (e) {
    btn.disabled = false;
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  }
}

// --- パネル2へ追加 ---
async function loadAppsPanel2() {
  const listEl = document.getElementById('apps-panel2-list');
  const statusEl = document.getElementById('apps-panel2-status');
  if (!listEl) return;
  listEl.innerHTML = '<p class="muted"><span class="spinner"></span> パネル2情報を取得中...</p>';
  try {
    const resp = await fetch('/api/apps/panel2');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    const items = data.shortcuts || [];
    if (!data.panel2_exists) {
      listEl.innerHTML = '<p class="muted">パネル2が見つかりません (Xfceパネル設定を確認してください)。</p>';
    } else {
      listEl.innerHTML = items.map(it => {
        const badge = it.created
          ? '<span class="badge badge-active">追加済み</span>'
          : it.source_found
            ? '<span class="badge badge-other">未追加</span>'
            : '<span class="badge badge-warn">アプリ未導入</span>';
        const disabled = it.source_found && !it.created ? '' : 'disabled';
        return `
          <div style="display:flex;gap:0.6rem;align-items:center;padding:0.35rem 0;border-bottom:1px solid var(--border);">
            <input type="checkbox" class="apps-panel2-check" value="${escapeHtml(it.key)}" ${disabled}>
            <span style="flex:1;">${escapeHtml(it.label)}</span>${badge}
          </div>`;
      }).join('');
    }
    statusEl.className = 'status-msg';
    statusEl.textContent = '';
  } catch (e) {
    listEl.innerHTML = '';
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `パネル2情報取得エラー: ${e.message}`;
  }
}

async function addSelectedToPanel2() {
  const checks = Array.from(document.querySelectorAll('.apps-panel2-check:checked'));
  if (checks.length === 0) {
    showStatus('パネル2に追加する項目を選択してください', 'error');
    return;
  }
  const keys = checks.map(c => c.value);
  const statusEl = document.getElementById('apps-panel2-status');
  const btn = document.getElementById('btn-apps-panel2');
  btn.disabled = true;
  statusEl.className = 'status-msg show info';
  statusEl.innerHTML = '<span class="spinner"></span> パネル2に追加中...';
  try {
    const resp = await fetch('/api/apps/panel2', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ shortcuts: keys }),
    });
    const data = await resp.json().catch(() => ({}));
    btn.disabled = false;
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
    statusEl.textContent = data.message || '';
    showStatus(data.message || 'パネル2に追加しました', data.success ? 'success' : 'error');
    loadAppsPanel2();
  } catch (e) {
    btn.disabled = false;
    statusEl.className = 'status-msg show error';
    statusEl.textContent = `エラー: ${e.message}`;
  }
}

// --- Webアプリ: Ookla Speedtest CLI ---
async function loadSpeedtestStatus() {
  const badgeEl = document.getElementById('speedtest-badge');
  const detailEl = document.getElementById('speedtest-detail');
  const runBtn = document.getElementById('btn-speedtest-run');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  try {
    const resp = await fetch('/api/speedtest/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    badgeEl.innerHTML = data.installed
      ? '<span class="badge badge-active">導入済み</span>'
      : '<span class="badge badge-other">未導入</span>';
    if (detailEl) {
      detailEl.textContent = data.installed
        ? `Ookla Speedtest CLI ${data.version || ''} (${data.path || ''})`
        : '「インストール」を押すと Ookla 公式 CLI を導入します。';
    }
    if (runBtn) runBtn.disabled = !data.installed;
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (detailEl) detailEl.textContent = `状態取得エラー: ${e.message}`;
    if (runBtn) runBtn.disabled = true;
  }
}

async function installSpeedtest() {
  const statusEl = document.getElementById('speedtest-status');
  const btn = document.getElementById('btn-speedtest-install');
  if (!confirm('Ookla Speedtest CLI をインストールしますか？\n\n'
      + '公式サイトから Linux バイナリをダウンロードし、/usr/local/bin/speedtest に配置します。')) return;
  if (btn) btn.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> インストール中...';
  }
  try {
    const resp = await fetch('/api/speedtest/install', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || '';
    }
    showStatus(data.message || 'インストールが完了しました', data.success ? 'success' : 'error');
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  } finally {
    if (btn) btn.disabled = false;
    await loadSpeedtestStatus();
  }
}

async function runSpeedtest() {
  const statusEl = document.getElementById('speedtest-status');
  const resultEl = document.getElementById('speedtest-result');
  const btn = document.getElementById('btn-speedtest-run');
  if (btn) btn.disabled = true;
  if (resultEl) resultEl.style.display = 'none';
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> 日本のサーバーを検索し、計測中... (最大 1 分程度)';
  }
  try {
    const resp = await fetch('/api/speedtest/run', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    const setText = (id, text) => {
      const el = document.getElementById(id);
      if (el) el.textContent = text;
    };
    setText('speedtest-download', `${data.download_mbps} Mbps`);
    setText('speedtest-upload', `${data.upload_mbps} Mbps`);
    setText('speedtest-ping', `${data.ping_ms} ms`);
    setText('speedtest-jitter', `${data.jitter_ms} ms`);
    setText('speedtest-loss', `${data.packet_loss ?? 0} %`);
    setText('speedtest-server',
      [data.server?.name, data.server?.location].filter(Boolean).join(' / ') || '--');
    const urlEl = document.getElementById('speedtest-url');
    if (urlEl) {
      if (data.result_url) {
        const a = document.createElement('a');
        a.href = data.result_url;
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        a.textContent = 'Speedtest 結果を見る';
        urlEl.replaceChildren(a);
      } else {
        urlEl.textContent = '--';
      }
    }
    if (resultEl) resultEl.style.display = 'grid';
    if (statusEl) {
      statusEl.className = 'status-msg show success';
      statusEl.textContent = '計測が完了しました。';
    }
    showStatus('スピードテストが完了しました', 'success');
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `計測エラー: ${e.message}`;
    }
    showStatus(`スピードテストに失敗しました: ${e.message}`, 'error');
  } finally {
    if (btn) btn.disabled = false;
  }
}

// --- Webアプリ: Ventoy-UI ---
async function loadVentoyUI() {
  const badgeEl = document.getElementById('ventoy-ui-badge');
  const detailEl = document.getElementById('ventoy-ui-detail');
  const statusEl = document.getElementById('ventoy-ui-status');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  if (statusEl) { statusEl.className = 'status-msg'; statusEl.textContent = ''; }
  try {
    const resp = await fetch('/api/ventoyui/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderVentoyUI(data);
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderVentoyUI(data) {
  const badgeEl = document.getElementById('ventoy-ui-badge');
  const detailEl = document.getElementById('ventoy-ui-detail');
  if (!badgeEl) return;
  badgeEl.innerHTML = data.installed
    ? '<span class="badge badge-active">導入済み</span>'
    : '<span class="badge badge-other">未導入</span>';
  if (detailEl) {
    const parts = [];
    if (data.active) parts.push(`サービス: ${data.active}`);
    if (data.url) parts.push(data.url);
    else if (data.installed) parts.push('URLを取得できませんでした');
    detailEl.textContent = parts.join(' / ');
  }
}

async function installVentoyUI() {
  const statusEl = document.getElementById('ventoy-ui-status');
  const btn = document.getElementById('btn-ventoy-ui-install');
  if (!confirm('Ventoy-UIをインストールしますか？\n\n同梱ソースを /opt/ventoy-ui に配置し、systemd サービス (ventoy-ui) として登録・起動します。\nアプリ自体は別タブで開きます。\n数分かかる場合があります。')) return;
  if (btn) btn.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> インストール中...';
  }
  try {
    const resp = await fetch('/api/ventoyui/install', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (btn) btn.disabled = false;
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || '';
    }
    showStatus(data.message || 'インストールが完了しました', data.success ? 'success' : 'error');
    loadVentoyUI();
  } catch (e) {
    if (btn) btn.disabled = false;
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  }
}

async function openVentoyUI() {
  const statusEl = document.getElementById('ventoy-ui-status');
  try {
    const resp = await fetch('/api/ventoyui/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderVentoyUI(data);
    if (data.installed && data.url) {
      window.open(data.url, '_blank');
      return;
    }
    if (data.installed) {
      if (statusEl) {
        statusEl.className = 'status-msg show info';
        statusEl.textContent = 'Ventoy-UIはインストール済みですが、URLを取得できませんでした。';
      }
      showStatus('Ventoy-UIはインストール済みです。URLを取得できませんでした。', 'info');
      return;
    }
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = 'Ventoy-UIはまだインストールされていません。「インストール」を押してください。';
    }
    showStatus('Ventoy-UIはまだインストールされていません', 'error');
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  }
}

// fetch に上限時間を付け、応答が返らないまま「...しています」表示が固まらないようにする。
async function fetchWithTimeout(url, options = {}, timeoutMs = 45000) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await fetch(url, { ...options, signal: controller.signal });
  } finally {
    clearTimeout(timer);
  }
}

function opencodeErrorText(e) {
  return e && e.name === 'AbortError'
    ? 'タイムアウトしました (45秒)。OpenCode サービスの状態を確認してください。'
    : e.message;
}

// --- Webアプリ: OpenCode Desktop ---
// 公式 CLI (curl インストーラ) と Desktop (.deb) で導入し、
// Tailscale Serve の HTTPS:3379 でテールネット内のみ公開する。
// 既存の Serve 設定を壊さないよう reset は使わず、Funnel / HTTP 公開 / バインド先変更も行わない。
// serve 設定の変更は root または tailscale operator しかできないため sudo で実行する
// (非 operator ユーザーだと "Access denied: serve config denied" になる)。
async function installOpenCodeDesktop() {
  // どのユーザーでサービスを起動するかはバックエンドの get_primary_user() に合わせる。
  // 以前はシェル側で UID 1000 を探し、見つからないと id -un (root の場合あり) に
  // フォールバックしていたため、root が 49374 を占有して「開く」が失敗していた。
  let principal;
  try {
    const resp = await fetch('/api/opencode-desktop/user');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || 'プライマリユーザーを取得できませんでした');
    principal = data;
  } catch (e) {
    showOpenCodeError(`プライマリユーザーの取得に失敗しました: ${e.message}`);
    return;
  }
  // sh -c '...' の引用を壊さないよう、ユーザー名とホームは安全な文字だけ許可する。
  if (!/^[A-Za-z0-9._-]+$/.test(principal.username)
      || !/^\/[A-Za-z0-9._\/-]+$/.test(principal.home)
      || (principal.runtime_dir && !/^\/run\/user\/[0-9]+$/.test(principal.runtime_dir))
      || !Number.isInteger(principal.uid) || principal.uid < 1000) {
    showOpenCodeError(`プライマリユーザーの情報が想定外です: ${principal.username} ${principal.home}`);
    return;
  }

  if (!confirm('OpenCode Desktopをインストールしますか？\n\n'
      + '公式 CLI (curl インストーラ) と Desktop (.deb) を導入し、ログイン時の自動起動を設定します。\n'
      + `ポート 49374 が空いていればログインユーザー (${principal.username}) でサービスを起動し、`
      + '既に待ち受けている場合はそのまま利用します (サービスは停止しません)。\n'
      + 'その後、Tailscale Serve で HTTPS の 3379 番をローカルの 49374 へプロキシします。\n'
      + '公開先はテールネットのみで、LAN や HTTP には公開しません。既存の Serve 設定は変更しません。\n'
      + '処理はターミナルで実行されます。')) return;

  // ログイン時の自動起動 (GNOME/KDE が読み込む XDG autostart)。
  const autostartCmd = "printf '%s\\n' '[Desktop Entry]' 'Type=Application' 'Name=OpenCode' "
    + "'Comment=Open source AI coding agent' 'Exec=opencode-desktop %U' 'Terminal=false' "
    + "'Icon=ai.opencode.desktop' 'StartupWMClass=ai.opencode.desktop' 'Categories=Development;' "
    + "'X-KDE-Autostart=true' 'X-GNOME-Autostart-enabled=true' "
    + '> "$HOME/.config/autostart/opencode-desktop.desktop"';
  // 公式 CLI のインストーラが配置する本体を優先する。
  // bash 固有の代入・コマンド置換を sh -c 内に閉じ込み、fish 等にも貼り付けられるようにする。
  // 既に 49374 が待ち受けていたらそのサービスそのものを使う。ここで service stop すると
  // debian-UI 自身の opencode サービスまで止まり、後続の Serve 設定まで到達しない。
  const asUser = (cmd) => `sudo -u "${principal.username}" `
    + `env HOME="${principal.home}" `
    + (principal.runtime_dir ? `XDG_RUNTIME_DIR="${principal.runtime_dir}" ` : '')
    + cmd;
  const serviceCmd = "sh -c '"
    + `B="${principal.home}/.opencode/bin/opencode"; [ -x "$B" ] || B=/usr/bin/opencode; [ -x "$B" ] || B=opencode; `
    + 'if ss -ltn "sport = :49374" 2>/dev/null | grep -q ":49374"; then '
    + '  echo "ポート 49374 は既に待ち受け中です。既存のサービスを利用します。"; '
    + 'else '
    + asUser('"$B" service start; ')
    + 'fi; '
    + asUser('"$B" service status || true')
    + "'";
  // Desktop (.deb) のダウンロードとインストールも sh -c 内に閉じ込み、アーキテクチャを自動選択する。
  const desktopDebCmd = "sh -c 'A=$(uname -m); "
    + 'case "$A" in aarch64|arm64) D=opencode-desktop-linux-arm64.deb;; *) D=opencode-desktop-linux-amd64.deb;; esac; '
    + 'curl -fsSL "https://github.com/anomalyco/opencode/releases/latest/download/$D" -o "/tmp/$D" '
    + '&& sudo apt-get install -y "/tmp/$D"\'';
  // serve 設定はサービスの成否に縛られないよう、同一行内で ; で後段に置く
  // (途中で止まると未設定になるため)。別行にすると、長いインストールの実行中に
  // ターミナルへ先読み入力した後続行がフラッシュされて実行されないことがある。
  // ; と && は fish でも有効。
  const installCmd = [
    'curl -fsSL https://opencode.ai/v2/install | bash',
    desktopDebCmd,
    'mkdir -p "$HOME/.config/autostart"',
    autostartCmd,
    serviceCmd,
  ].join(' && ') + '; sudo tailscale serve --bg --https=3379 http://127.0.0.1:49374'
    + '; sudo tailscale serve status\n';

  await sendToTerminal(
    installCmd,
    'OpenCode Desktop のインストールをターミナルで実行します。完了まで待ってください。'
  );
}

// --- Webアプリ: ヘッドレスブラウザ (Playwright + Chromium) のインストール ---
async function installOpenCodeHeadlessBrowser() {
  if (!confirm('ヘッドレスブラウザをインストールしますか？\n\n'
      + '/tmp/opencode/venv に Playwright と Chromium を導入し、user_agent / locale=ja-JP の設定スクリプトを配置します。\n'
      + '処理はターミナルで実行されます。')) return;

  // 設定スクリプトはバックエンドに配置させ、実行ユーザーの所有物として置く。
  try {
    const resp = await fetch('/api/opencode-desktop/headless-script', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || '設定スクリプトの配置に失敗しました');
  } catch (e) {
    showOpenCodeError(`設定スクリプトの配置に失敗しました: ${e.message}`);
    return;
  }

  const installCmd = [
    'mkdir -p /tmp/opencode',
    'python3 -m venv /tmp/opencode/venv',
    '/tmp/opencode/venv/bin/pip install --quiet playwright',
    '/tmp/opencode/venv/bin/playwright install chromium',
  ].join(' && ') + '\n';

  await sendToTerminal(
    installCmd,
    'ヘッドレスブラウザのインストールをターミナルで実行します。完了まで待ってください。'
  );
}

// --- Webアプリ: OpenCode Desktop を最小化で起動する ---
// --- 設定: デスクトップ環境 (AIブラウザ操作用の仮想画面) ---
const AI_BROWSER_BUTTON_IDS = [
  'btn-ai-browser-install', 'btn-ai-browser-start', 'btn-ai-browser-stop',
  'btn-ai-browser-disable', 'btn-ai-browser-restart', 'btn-ai-browser-open',
  'btn-ai-browser-password',
];
let aiBrowserLastStatus = null;

function aiBrowserSetButtonsDisabled(disabled) {
  AI_BROWSER_BUTTON_IDS.forEach(id => {
    const el = document.getElementById(id);
    if (el) el.disabled = disabled;
  });
}

async function loadAiBrowserStatus() {
  const badgeEl = document.getElementById('ai-browser-badge');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  try {
    const resp = await fetch('/api/ai-browser/status');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderAiBrowserStatus(data);
  } catch (e) {
    aiBrowserLastStatus = null;
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    const detailEl = document.getElementById('ai-browser-detail');
    if (detailEl) detailEl.textContent = `状態取得エラー: ${e.message}`;
  }
}

function renderAiBrowserStatus(data) {
  aiBrowserLastStatus = data;
  const badgeEl = document.getElementById('ai-browser-badge');
  const detailEl = document.getElementById('ai-browser-detail');
  const installed = data.installed === true;
  const unitInstalled = data.unit_installed === true;
  const running = data.running === true;
  const unitActive = data.unit_state === 'active';

  if (badgeEl) {
    if (running) {
      badgeEl.innerHTML = '<span class="badge badge-active">稼働中</span>';
    } else if (installed && unitActive) {
      badgeEl.innerHTML = '<span class="badge badge-warn">応答なし</span>';
    } else if (installed) {
      badgeEl.innerHTML = '<span class="badge badge-other">導入済み・停止中</span>';
    } else if (unitInstalled || data.packages_installed) {
      badgeEl.innerHTML = '<span class="badge badge-warn">未完了</span>';
    } else {
      badgeEl.innerHTML = '<span class="badge badge-other">未導入</span>';
    }
  }

  if (detailEl) {
    const parts = [];
    const missing = Object.entries(data.packages || {})
      .filter(([, ok]) => !ok).map(([name]) => name);
    if (missing.length) parts.push(`未導入パッケージ: ${missing.join(', ')}`);
    if (unitInstalled) {
      parts.push(`サービス: ${data.unit_state || '不明'} / 自動起動: ${data.unit_enabled ? '有効' : '無効'} / linger: ${data.linger ? '有効' : '無効'}`);
    } else if (!missing.length) {
      parts.push('サービスはまだ登録されていません。「インストール」で登録して起動します。');
    }
    if (running || unitActive) {
      parts.push(`CDP: ${data.cdp_url || ''} / DISPLAY=${data.display || ':99'} / VNC: 127.0.0.1:${data.vnc_port || 5999}`);
      parts.push(`プロファイル: ${data.profile_dir || ''}`);
    }
    detailEl.textContent = parts.join(' / ');
  }

  const setBtn = (id, disabled) => {
    const el = document.getElementById(id);
    if (el) el.disabled = disabled;
  };
  setBtn('btn-ai-browser-install', running);
  setBtn('btn-ai-browser-start', !unitInstalled || running || unitActive);
  setBtn('btn-ai-browser-stop', !unitActive && !running);
  setBtn('btn-ai-browser-disable', !unitInstalled || (!data.unit_enabled && !running));
  setBtn('btn-ai-browser-restart', !unitInstalled);
  setBtn('btn-ai-browser-open', !running);
  setBtn('btn-ai-browser-password', !unitInstalled);
}

async function runAiBrowserAction(url, statusId, fallback, confirmMessage, busyMessage) {
  if (confirmMessage && !confirm(confirmMessage)) return false;
  const statusEl = document.getElementById(statusId);
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> ' + (busyMessage || '処理中...');
  }
  aiBrowserSetButtonsDisabled(true);
  try {
    const resp = await fetch(url, { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || fallback;
    }
    showStatus(data.message || fallback, data.success ? 'success' : 'error');
    if (data.installed !== undefined || data.packages) {
      renderAiBrowserStatus(data);
    } else if (data.success) {
      await loadAiBrowserStatus();
    }
    return !!data.success;
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
    return false;
  } finally {
    aiBrowserSetButtonsDisabled(false);
    if (aiBrowserLastStatus) renderAiBrowserStatus(aiBrowserLastStatus);
  }
}

async function installAiBrowser() {
  return runAiBrowserAction(
    '/api/ai-browser/install',
    'ai-browser-status', 'AIブラウザ用デスクトップ環境をインストールしました。',
    'AIブラウザ操作用の仮想デスクトップ環境をインストールしますか？\n\n'
      + 'apt で次を導入します (数分かかります):\n'
      + 'xvfb / openbox / chromium / chromium-l10n / x11vnc / fonts-noto-cjk / fcitx5 / fcitx5-mozc\n\n'
      + 'あわせてランチャーとユーザーサービスを登録し、linger を有効化して起動します。'
      + 'Chromium のプロファイルは ~/.config/chromium-ai に保存されます。',
    'インストール中... (パッケージ導入に数分かかります)'
  );
}

async function startAiBrowser() {
  return runAiBrowserAction(
    '/api/ai-browser/start',
    'ai-browser-status', 'AIブラウザ用デスクトップ環境を起動しました。',
    null,
    '起動中...'
  );
}

async function stopAiBrowser() {
  return runAiBrowserAction(
    '/api/ai-browser/stop',
    'ai-browser-status', 'AIブラウザ用デスクトップ環境を停止しました。',
    'AIブラウザ用デスクトップ環境を停止しますか？\n\n'
      + 'Chromium を終了します (ログイン状態はプロファイルに保持されます)。',
    '停止中...'
  );
}

async function disableAiBrowser() {
  return runAiBrowserAction(
    '/api/ai-browser/disable',
    'ai-browser-status', 'AIブラウザ用デスクトップ環境の自動起動を無効化しました。',
    'AIブラウザ用デスクトップ環境の自動起動を無効化して停止しますか？\n\n'
      + '次回のPC起動時にも自動で上がらなくなります（「停止」と違い、自動起動の設定自体を外します）。'
      + '再び自動起動させるには「開始」を押してください。',
    '無効化中...'
  );
}

async function restartAiBrowser() {
  return runAiBrowserAction(
    '/api/ai-browser/restart',
    'ai-browser-status', 'AIブラウザ用デスクトップ環境を再起動しました。',
    null,
    '再起動中...'
  );
}

async function resetAiBrowserPassword() {
  return runAiBrowserAction(
    '/api/ai-browser/password-reset',
    'ai-browser-status', 'VNC パスワードを再生成しました。',
    'VNC パスワードを再生成しますか？\n\n'
      + '旧パスワードは無効になります。稼働中の場合はサービスも再起動します。',
    'パスワードを再生成中...'
  );
}

function openAiBrowserScreen() {
  const statusEl = document.getElementById('ai-browser-status');
  if (!aiBrowserLastStatus || !aiBrowserLastStatus.running) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = '仮想画面が起動していません。「開始」を押してから開いてください。';
    }
    return;
  }
  window.open(location.origin + '/static/ai-browser-screen.html', '_blank');
}

async function loadOpenCodeDesktopMinimize() {
  const checkbox = document.getElementById('opencode-desktop-minimize-start');
  const detailEl = document.getElementById('opencode-desktop-minimize-detail');
  if (!checkbox) return;
  try {
    const resp = await fetch('/api/opencode-desktop/minimize-start');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    checkbox.checked = !!data.enabled;
    if (detailEl) detailEl.textContent = data.detail || '';
  } catch (e) {
    checkbox.disabled = true;
    if (detailEl) detailEl.textContent = `状態取得エラー: ${e.message}`;
  }
}

async function toggleOpenCodeDesktopMinimize(checkbox) {
  const detailEl = document.getElementById('opencode-desktop-minimize-detail');
  const requested = checkbox.checked;
  checkbox.disabled = true;
  try {
    const resp = await fetch('/api/opencode-desktop/minimize-start', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enabled: requested }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || '設定に失敗しました');
    checkbox.checked = !!data.enabled;
    if (detailEl) detailEl.textContent = data.detail || '';
    const el = document.getElementById('opencode-desktop-info');
    if (el) {
      el.className = 'status-msg show success';
      el.textContent = data.message || '';
    }
  } catch (e) {
    checkbox.checked = !requested;
    showOpenCodeError(`最小化で起動の設定に失敗しました: ${e.message}`);
  } finally {
    checkbox.disabled = false;
  }
}

// --- Webアプリ: OpenCode Desktop を開く / サービスを再起動 ---
async function openOpenCodeDesktop() {
  try {
    const resp = await fetch('/api/opencode-desktop/url');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || 'URLを取得できませんでした');
    window.open(data.url, '_blank');
  } catch (e) {
    showOpenCodeError(`URLの取得に失敗しました: ${e.message}`);
  }
}

async function restartOpenCodeDesktop() {
  const el = document.getElementById('opencode-desktop-info');
  if (el) {
    el.className = 'status-msg show info';
    el.textContent = 'OpenCodeサービスを再起動しています...';
  }
  try {
    const resp = await fetchWithTimeout('/api/opencode-desktop/restart', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || '再起動に失敗しました');
    if (el) {
      el.className = 'status-msg show success';
      el.textContent = data.message || 'OpenCodeサービスを再起動しました。';
    }
  } catch (e) {
    showOpenCodeError(`OpenCodeサービスの再起動に失敗しました: ${opencodeErrorText(e)}`);
  }
}

// --- Webアプリ: noVNC同時表示 (OpenCode とこのPCの画面の分割表示) ---
// 画面は VNC サーバー (方式は自動選択) が配信し、noVNC は debian-UI と同一
// オリジンで中継する。初回は VNC サーバーの導入とユーザーサービス起動を
// バックエンドが行う。初回接続時はこのPCの画面に画面共有の許可ダイアログが
// 表示される場合があるため、実機で許可してもらう
// (許可は記憶され次回以降は不要。X11 セッションではダイアログ自体が出ない)。
async function setupOpenCodeNovncScreen() {
  const el = document.getElementById('opencode-desktop-info');
  if (el) {
    el.className = 'status-msg show info';
    el.textContent = 'noVNCの準備をしています（初回は VNC サーバーの導入を行います）...';
  }
  try {
    const resp = await fetch('/api/opencode-desktop/novnc-setup', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success && handleVncNeedTerminal(data)) return;
    if (!data.success) throw new Error(data.message || 'noVNCの準備に失敗しました');
    const url = location.origin + '/static/novnc-screen.html';
    if (el) {
      el.className = 'status-msg show success';
      el.innerHTML = escapeHtml(data.message || 'noVNC同時表示の準備ができました。')
        + '<br><a href="' + escapeHtml(url) + '" target="_blank" rel="noopener noreferrer">noVNC同時表示ページを開く</a>'
        + ' <code style="user-select:all;">' + escapeHtml(url) + '</code>';
    }
    window.open(url, '_blank');
  } catch (e) {
    showOpenCodeError(`noVNCの準備に失敗しました: ${e.message}`);
  }
}

// --- Webアプリ: OpenCode Desktop のペアリングリンク / パスワード表示 ---
// 表示中の値のうち、「コピー」ボタンを出したものだけを保持する (秘密情報は残さない)。
let opencodeInfoCopyValue = null;

function showOpenCodeInfo(label, value, note, copyable = false) {
  const el = document.getElementById('opencode-desktop-info');
  if (!el) return;
  opencodeInfoCopyValue = copyable ? value : null;
  el.className = 'status-msg show info';
  // ワンタイムリンクはクリックで消費されないよう <a> にせず文字として表示する。
  const valueHtml = copyable
    ? '<div style="display:flex;align-items:center;gap:0.5rem;flex-wrap:wrap;">'
      + `<code style="user-select:all;">${escapeHtml(value)}</code>`
      + '<button type="button" class="btn btn-sm btn-secondary" id="btn-opencode-info-copy" '
      + 'onclick="copyOpenCodeInfo()">コピー</button>'
      + '</div>'
    : `<code style="user-select:all;">${escapeHtml(value)}</code>`;
  el.innerHTML = `<strong>${escapeHtml(label)}</strong><br>`
    + valueHtml
    + (note ? `<br><span class="muted">${escapeHtml(note)}</span>` : '');
}

async function copyOpenCodeInfo() {
  const value = opencodeInfoCopyValue;
  if (!value) return;
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(value);
    } else {
      // HTTP ページや古いブラウザ向けのフォールバック。
      const ta = document.createElement('textarea');
      ta.value = value;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand('copy');
      ta.remove();
      if (!ok) throw new Error('クリップボードへのコピーが拒否されました');
    }
    const btn = document.getElementById('btn-opencode-info-copy');
    if (btn) {
      btn.textContent = 'コピーしました';
      setTimeout(() => { btn.textContent = 'コピー'; }, 1500);
    }
  } catch (e) {
    const btn = document.getElementById('btn-opencode-info-copy');
    if (btn) btn.textContent = `コピー失敗: ${e.message}`;
  }
}

function hideOpenCodeInfo() {
  opencodeInfoCopyValue = null;
  const el = document.getElementById('opencode-desktop-info');
  if (el) {
    el.className = 'status-msg';
    el.textContent = '';
  }
}

function showOpenCodeError(msg) {
  opencodeInfoCopyValue = null;
  const el = document.getElementById('opencode-desktop-info');
  if (el) {
    el.className = 'status-msg show error';
    el.textContent = msg;
  }
}

async function showOpenCodePairLink() {
  const el = document.getElementById('opencode-desktop-info');
  if (el) {
    el.className = 'status-msg show info';
    el.textContent = 'ペアリングリンクを発行しています...';
  }
  try {
    const resp = await fetchWithTimeout('/api/opencode-desktop/pair', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || 'ペアリングリンクを取得できませんでした');
    // ワンタイムリンクなのでクリックで消費されないよう文字として表示する。
    showOpenCodeInfo('Pairing link (1回限り・5分で失効)', data.link,
                     'このリンクをブラウザで開くとサインインできます。', true);
  } catch (e) {
    showOpenCodeError(`ペアリングリンクの取得に失敗しました: ${opencodeErrorText(e)}`);
  }
}

async function showOpenCodePassword() {
  const el = document.getElementById('opencode-desktop-info');
  if (el) {
    el.className = 'status-msg show info';
    el.textContent = 'パスワードを確認しています...';
  }
  try {
    const resp = await fetchWithTimeout('/api/opencode-desktop/password');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (!data.success) throw new Error(data.message || 'パスワードを取得できませんでした');
    showOpenCodeInfo('Basic認証パスワード (ユーザー名: opencode)', data.password,
                     '秘密情報です。画面から離れる際は「非表示」を押してください。');
  } catch (e) {
    showOpenCodeError(`パスワードの取得に失敗しました: ${opencodeErrorText(e)}`);
  }
}

// --- 設定: ノートPCで画面を閉じてもスリープしない (systemd-logind) ---
async function loadLidSwitch() {
  const badgeEl = document.getElementById('lid-switch-badge');
  const detailEl = document.getElementById('lid-switch-detail');
  const statusEl = document.getElementById('lid-switch-status');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  if (statusEl) { statusEl.className = 'status-msg'; statusEl.textContent = ''; }
  try {
    const resp = await fetch('/api/system/lid-switch');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderLidSwitch(data);
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderLidSwitch(data) {
  const badgeEl = document.getElementById('lid-switch-badge');
  const detailEl = document.getElementById('lid-switch-detail');
  if (!badgeEl) return;
  badgeEl.innerHTML = data.enabled
    ? '<span class="badge badge-active">有効</span>'
    : '<span class="badge badge-other">無効</span>';
  if (detailEl) detailEl.textContent = data.detail || '';
}

async function setLidSwitch(enable) {
  const statusEl = document.getElementById('lid-switch-status');
  const btnEnable = document.getElementById('btn-lid-switch-enable');
  const btnDisable = document.getElementById('btn-lid-switch-disable');
  if (!confirm(enable
    ? '「ノートPCで画面を閉じてもスリープしない」を有効にしますか？\n蓋閉じ時の動作を ignore に設定し systemd-logind を再起動します。'
    : '「ノートPCで画面を閉じてもスリープしない」を無効にしますか？\n蓋を閉じると通常通りスリープするよう戻します。')) return;
  if (btnEnable) btnEnable.disabled = true;
  if (btnDisable) btnDisable.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> 設定を適用中...';
  }
  try {
    const resp = await fetch('/api/system/lid-switch', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enable }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (data.success) {
      if (statusEl) {
        statusEl.className = 'status-msg show success';
        statusEl.textContent = data.message || '設定を適用しました。';
      }
      renderLidSwitch(data);
      showStatus(data.message || '設定を適用しました', 'success');
    } else {
      if (statusEl) {
        statusEl.className = 'status-msg show error';
        statusEl.textContent = data.message || '設定に失敗しました。';
      }
    }
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  } finally {
    if (btnEnable) btnEnable.disabled = false;
    if (btnDisable) btnDisable.disabled = false;
  }
}

// --- 設定: 画面をブランクにしない (xfce4-power-manager + X11 DPMS) ---
async function loadNoBlank() {
  const badgeEl = document.getElementById('no-blank-badge');
  const detailEl = document.getElementById('no-blank-detail');
  const statusEl = document.getElementById('no-blank-status');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  if (statusEl) { statusEl.className = 'status-msg'; statusEl.textContent = ''; }
  try {
    const resp = await fetch('/api/system/no-blank');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderNoBlank(data);
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderNoBlank(data) {
  const badgeEl = document.getElementById('no-blank-badge');
  const detailEl = document.getElementById('no-blank-detail');
  if (!badgeEl) return;
  badgeEl.innerHTML = data.enabled
    ? '<span class="badge badge-active">有効</span>'
    : '<span class="badge badge-other">無効</span>';
  if (detailEl) detailEl.textContent = data.detail || '';
}

async function setNoBlank(enable) {
  const statusEl = document.getElementById('no-blank-status');
  const btnEnable = document.getElementById('btn-no-blank-enable');
  const btnDisable = document.getElementById('btn-no-blank-disable');
  if (!confirm(enable
    ? '「画面をブランクにしない」を有効にしますか？\nXfce の電源管理で画面消灯を無効化し、X11 の DPMS / スクリーンセーバーもオフにします (ログイン時にも自動適用されます)。'
    : '「画面をブランクにしない」を無効にしますか？\nautostart とスクリプトを削除し、設定を元に戻します。')) return;
  if (btnEnable) btnEnable.disabled = true;
  if (btnDisable) btnDisable.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> 設定を適用中...';
  }
  try {
    const resp = await fetch('/api/system/no-blank', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enable }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (data.success) {
      if (statusEl) {
        statusEl.className = 'status-msg show success';
        statusEl.textContent = data.message || '設定を適用しました。';
      }
      renderNoBlank(data);
      showStatus(data.message || '設定を適用しました', 'success');
    } else {
      if (statusEl) {
        statusEl.className = 'status-msg show error';
        statusEl.textContent = data.message || '設定に失敗しました。';
      }
      renderNoBlank(data);
    }
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  } finally {
    if (btnEnable) btnEnable.disabled = false;
    if (btnDisable) btnDisable.disabled = false;
  }
}

// --- 設定: 空のパスワードキーリング作成 ---
// 参考: hirogura.com/post/80137#hg-toc-3
async function loadEmptyKeyring() {
  const badgeEl = document.getElementById('empty-keyring-badge');
  const detailEl = document.getElementById('empty-keyring-detail');
  const statusEl = document.getElementById('empty-keyring-status');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  if (statusEl) { statusEl.className = 'status-msg'; statusEl.textContent = ''; }
  try {
    const resp = await fetch('/api/system/empty-keyring');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderEmptyKeyring(data);
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderEmptyKeyring(data) {
  const badgeEl = document.getElementById('empty-keyring-badge');
  const detailEl = document.getElementById('empty-keyring-detail');
  if (!badgeEl) return;
  badgeEl.innerHTML = data.created
    ? '<span class="badge badge-active">作成済み</span>'
    : '<span class="badge badge-other">未作成</span>';
  if (detailEl) detailEl.textContent = data.detail || '';
}

async function createEmptyKeyring() {
  const statusEl = document.getElementById('empty-keyring-status');
  const btn = document.getElementById('btn-empty-keyring-create');
  if (!confirm('空のパスワードキーリングを作成しますか？\n\n空パスワードの「Default keyring」を作成してデフォルトに指定します。既存のキーリングは上書きせず、既存のデフォルト指定は退避します。作成後は再起動してください。')) return;
  if (btn) btn.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> キーリングを作成中...';
  }
  try {
    const resp = await fetch('/api/system/empty-keyring', { method: 'POST' });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || '';
    }
    renderEmptyKeyring(data);
    showStatus(data.message || 'キーリングを作成しました', data.success ? 'success' : 'error');
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  } finally {
    if (btn) btn.disabled = false;
  }
}

// --- 設定: 起動ログを表示する ---
async function loadBootLog() {
  const badgeEl = document.getElementById('boot-log-badge');
  const detailEl = document.getElementById('boot-log-detail');
  const statusEl = document.getElementById('boot-log-status');
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  if (statusEl) { statusEl.className = 'status-msg'; statusEl.textContent = ''; }
  try {
    const resp = await fetch('/api/system/boot-log');
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderBootLog(data);
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderBootLog(data) {
  const badgeEl = document.getElementById('boot-log-badge');
  const detailEl = document.getElementById('boot-log-detail');
  if (!badgeEl) return;
  badgeEl.innerHTML = data.enabled
    ? '<span class="badge badge-active">表示する</span>'
    : '<span class="badge badge-other">表示しない</span>';
  if (detailEl) detailEl.textContent = data.detail || '';
}

async function setBootLog(enable) {
  const statusEl = document.getElementById('boot-log-status');
  const btnEnable = document.getElementById('btn-boot-log-enable');
  const btnDisable = document.getElementById('btn-boot-log-disable');
  if (!confirm(enable
    ? '起動ログを表示するようにしますか？\n\nGRUB の quiet / splash を外して update-grub を実行します。反映は次回起動からです。'
    : '起動ログを表示しないように戻しますか？\n\nGRUB に quiet splash を付けて update-grub を実行します。反映は次回起動からです。')) return;
  if (btnEnable) btnEnable.disabled = true;
  if (btnDisable) btnDisable.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> 設定中 (update-grub)...';
  }
  try {
    const resp = await fetch('/api/system/boot-log', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enable }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || '';
    }
    renderBootLog(data);
    showStatus(data.message || '設定しました', data.success ? 'success' : 'error');
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  } finally {
    if (btnEnable) btnEnable.disabled = false;
    if (btnDisable) btnDisable.disabled = false;
  }
}


// --- 設定: スタンバイ復帰時にロックしない / 画面を閉じたらサスペンド ---
async function loadToggleSetting(prefix, url, onLabel, offLabel) {
  const badgeEl = document.getElementById(`${prefix}-badge`);
  const detailEl = document.getElementById(`${prefix}-detail`);
  const statusEl = document.getElementById(`${prefix}-status`);
  if (!badgeEl) return;
  badgeEl.innerHTML = '<span class="badge badge-other">確認中...</span>';
  if (detailEl) detailEl.textContent = '';
  if (statusEl) { statusEl.className = 'status-msg'; statusEl.textContent = ''; }
  try {
    const resp = await fetch(url);
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    renderToggleSetting(prefix, data, onLabel, offLabel);
  } catch (e) {
    badgeEl.innerHTML = '<span class="badge badge-other">不明</span>';
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `状態取得エラー: ${e.message}`;
    }
  }
}

function renderToggleSetting(prefix, data, onLabel, offLabel) {
  const badgeEl = document.getElementById(`${prefix}-badge`);
  const detailEl = document.getElementById(`${prefix}-detail`);
  if (!badgeEl) return;
  badgeEl.innerHTML = data.enabled
    ? `<span class="badge badge-active">${onLabel}</span>`
    : `<span class="badge badge-other">${offLabel}</span>`;
  if (detailEl) detailEl.textContent = data.detail || '';
}

async function setToggleSetting(prefix, url, enable, confirmText, onLabel, offLabel) {
  const statusEl = document.getElementById(`${prefix}-status`);
  const btnEnable = document.getElementById(`btn-${prefix}-enable`);
  const btnDisable = document.getElementById(`btn-${prefix}-disable`);
  if (!confirm(confirmText)) return;
  if (btnEnable) btnEnable.disabled = true;
  if (btnDisable) btnDisable.disabled = true;
  if (statusEl) {
    statusEl.className = 'status-msg show info';
    statusEl.innerHTML = '<span class="spinner"></span> 設定中...';
  }
  try {
    const resp = await fetch(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ enable }),
    });
    const data = await resp.json().catch(() => ({}));
    if (!resp.ok) throw new Error(data.detail || `HTTP ${resp.status}`);
    if (statusEl) {
      statusEl.className = `status-msg show ${data.success ? 'success' : 'error'}`;
      statusEl.textContent = data.message || '';
    }
    renderToggleSetting(prefix, data, onLabel, offLabel);
    showStatus(data.message || '設定しました', data.success ? 'success' : 'error');
  } catch (e) {
    if (statusEl) {
      statusEl.className = 'status-msg show error';
      statusEl.textContent = `エラー: ${e.message}`;
    }
  } finally {
    if (btnEnable) btnEnable.disabled = false;
    if (btnDisable) btnDisable.disabled = false;
  }
}

function loadSuspendLock() {
  return loadToggleSetting('suspend-lock', '/api/system/suspend-lock', 'ロックしない', 'ロックする');
}

function setSuspendLock(enable) {
  return setToggleSetting('suspend-lock', '/api/system/suspend-lock', enable,
    enable
      ? 'スタンバイ復帰時にロックしないようにしますか？\n\nlight-locker の自動起動に --no-lock-on-suspend を付けます。反映は次回ログインからです。'
      : 'スタンバイ復帰時にロックするように戻しますか？',
    'ロックしない', 'ロックする');
}

function loadLidSuspend() {
  return loadToggleSetting('lid-suspend', '/api/system/lid-suspend', 'サスペンドする', 'しない');
}

async function setLidSuspend(enable) {
  await setToggleSetting('lid-suspend', '/api/system/lid-suspend', enable,
    enable
      ? '画面を閉じたらサスペンドするようにしますか？\n\nXfce 電源管理と systemd-logind の両方に設定します。「画面を閉じてもスリープしない」は無効になります。'
      : '画面を閉じたらサスペンドする設定を無効にしますか？',
    'サスペンドする', 'しない');
  loadLidSwitch();
}

// --- debian-UI Fleet (一括管理) ---
let fleetNodes = [];
let fleetDetectLoading = false;
let fleetSettings = { intervalMs: 5000, pauseHidden: false };
let fleetTimer = null;

const FLEET_SETTINGS_KEY = 'debianui_fleet_settings';

function loadFleetSettings() {
  try {
    const raw = JSON.parse(localStorage.getItem(FLEET_SETTINGS_KEY) || '{}');
    if ([5000, 10000, 15000, 30000, 60000].includes(raw.intervalMs)) {
      fleetSettings.intervalMs = raw.intervalMs;
    }
    if (typeof raw.pauseHidden === 'boolean') {
      fleetSettings.pauseHidden = raw.pauseHidden;
    }
  } catch (e) {}
  const selI = document.getElementById('fleet-interval-select');
  const selH = document.getElementById('fleet-hidden-select');
  if (selI) selI.value = String(fleetSettings.intervalMs);
  if (selH) selH.value = fleetSettings.pauseHidden ? 'on' : 'off';
}

function saveFleetSettings() {
  const selI = document.getElementById('fleet-interval-select');
  const selH = document.getElementById('fleet-hidden-select');
  if (selI) fleetSettings.intervalMs = parseInt(selI.value, 10) || 5000;
  if (selH) fleetSettings.pauseHidden = selH.value === 'on';
  try {
    localStorage.setItem(FLEET_SETTINGS_KEY, JSON.stringify(fleetSettings));
  } catch (e) {}
  restartFleetTimer();
  // 間隔を短くした場合は即時更新
  if (currentTab === 'fleet' && !(fleetSettings.pauseHidden && document.hidden)) {
    loadFleetPins();
  }
}

function restartFleetTimer() {
  if (fleetTimer) clearInterval(fleetTimer);
  fleetTimer = setInterval(() => {
    if (currentTab !== 'fleet') return;
    if (fleetSettings.pauseHidden && document.hidden) return;
    loadFleetPins();
  }, fleetSettings.intervalMs);
}

async function loadFleetPage() {
  loadFleetPins();
  if (fleetNodes.length) renderFleetDetect();
}

async function loadFleetPins() {
  const container = document.getElementById('fleet-pinned-container');
  try {
    const resp = await fetch('/api/fleet/pins', { cache: 'no-store' });
    const data = await resp.json();
    renderFleetPinned(data.pins || []);
  } catch (e) {
    container.innerHTML = `<p class="muted text-danger">ピン留め情報の取得エラー: ${escapeHtml(e.message)}</p>`;
  }
}

function renderFleetPinned(pins) {
  const container = document.getElementById('fleet-pinned-container');
  if (!pins.length) {
    container.innerHTML = '<p class="muted">ピン留めされたdebian-UIはありません。「debian-UI自動検出」で検出したサーバーをピン留めすると、ここに固定表示されます。</p>';
    return;
  }
  container.innerHTML = `<div class="stats-grid">${pins.map(n => renderFleetCard(n)).join('')}</div>`;
}

function renderFleetCard(n) {
  const name = n.hostname || n.key;
  const selfBadge = n.is_self ? '<span class="badge badge-active" style="font-size:0.62rem;">このPC</span>' : '';
  const offBadge = n.reachable ? '' : '<span class="badge badge-warn" style="font-size:0.62rem;">応答なし</span>';

  let body;
  if (n.reachable && n.info) {
    const inf = n.info;
    const tempTxt = (inf.cpu_temp !== null && inf.cpu_temp !== undefined) ? `${inf.cpu_temp}°C` : '--';
    body =
      fleetMetricRow('CPU使用率・温度', inf.cpu_percent, tempTxt) +
      fleetMetricRow('メモリ使用率', inf.mem_percent, `${fmtGiB(inf.mem_used)} / ${fmtGiB(inf.mem_total)}`) +
      fleetMetricRow('ディスク使用量', inf.disk_percent, `${fmtGiB(inf.disk_used)} / ${fmtGiB(inf.disk_total)}`);
  } else {
    body = '<div class="muted" style="font-size:0.78rem;padding:0.4rem 0;">debian-UIに接続できませんでした。</div>';
  }

  return `
    <div class="stat-card fleet-card${n.reachable ? '' : ' fleet-offline'}">
      <div class="fleet-card-head">
        <div class="wifi-ssid-cell">
          <svg class="icon-pin" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V6h1a2 2 0 0 0 0-4H8a2 2 0 0 0 0 4h1z"/></svg>
          <a class="fleet-host-link" href="${escapeHtml(n.url || '#')}" target="_blank" rel="noopener" title="新しいタブで開く">${escapeHtml(name)}</a>
          ${selfBadge}${offBadge}
        </div>
        <button class="btn btn-sm btn-secondary" onclick="unpinFleetNode('${escapeJs(n.key)}')" title="ピン留めを解除">解除</button>
      </div>
      ${body}
    </div>`;
}

function fleetMetricRow(label, pct, detail) {
  const p = (typeof pct === 'number') ? Math.round(pct) : null;
  const barClass = p === null ? '' : p > 80 ? 'danger' : p > 60 ? 'warn' : '';
  return `
    <div class="fleet-metric">
      <div class="fleet-metric-label">
        <span>${label}</span>
        <span><span class="fleet-metric-val">${p === null ? '--' : p + '%'}</span> <span class="fleet-metric-detail">${escapeHtml(detail || '')}</span></span>
      </div>
      <div class="stat-bar"><div class="stat-bar-fill ${barClass}" style="width:${p === null ? 0 : p}%;"></div></div>
    </div>`;
}

function fmtGiB(bytes) {
  if (bytes === null || bytes === undefined) return '--';
  const g = bytes / 1073741824;
  return g >= 1024 ? (g / 1024).toFixed(1) + ' TB' : g.toFixed(1) + ' GB';
}

async function detectFleet() {
  if (fleetDetectLoading) return;
  const btn = document.getElementById('btn-fleet-detect');
  const container = document.getElementById('fleet-detect-container');
  fleetDetectLoading = true;
  btn.disabled = true;
  container.innerHTML = '<p class="muted"><span class="spinner"></span> Tailnet内のdebian-UIを検出中... (ノード数によっては時間がかかります)</p>';
  try {
    const resp = await fetch('/api/fleet/detect', { cache: 'no-store' });
    const data = await resp.json();
    if (!resp.ok || data.success === false) throw new Error(data.error || `HTTP ${resp.status}`);
    fleetNodes = data.nodes || [];
    renderFleetDetect();
    showStatus(`稼働中のdebian-UIを${data.count}件検出しました`, data.count ? 'success' : 'info');
  } catch (e) {
    container.innerHTML = `<p class="muted text-danger">検出エラー: ${escapeHtml(e.message)}</p>`;
  } finally {
    fleetDetectLoading = false;
    btn.disabled = false;
  }
}

function renderFleetDetect() {
  const container = document.getElementById('fleet-detect-container');
  if (!fleetNodes.length) {
    container.innerHTML = '<p class="muted">Tailnet内に稼働中のdebian-UIは見つかりませんでした。</p>';
    return;
  }
  const rows = fleetNodes.map((n, i) => {
    const inf = n.info || {};
    const pinBtn = n.pinned
      ? `<button class="btn btn-sm btn-secondary" onclick="unpinFleetNode('${escapeJs(n.key)}')">解除</button>`
      : `<button class="btn btn-sm btn-primary" onclick="pinFleetNode(${i})">ピン留め</button>`;
    const st = n.reachable
      ? '<span class="badge badge-active">稼働中</span>'
      : '<span class="badge badge-other">応答なし</span>';
    let cpu = '--', mem = '--', disk = '--';
    if (n.reachable) {
      cpu = (inf.cpu_percent === null || inf.cpu_percent === undefined) ? '--'
        : `${Math.round(inf.cpu_percent)}%${(inf.cpu_temp !== null && inf.cpu_temp !== undefined) ? ` / ${inf.cpu_temp}°C` : ''}`;
      mem = (inf.mem_percent === null || inf.mem_percent === undefined) ? '--'
        : `${Math.round(inf.mem_percent)}% (${fmtGiB(inf.mem_used)} / ${fmtGiB(inf.mem_total)})`;
      disk = (inf.disk_percent === null || inf.disk_percent === undefined) ? '--'
        : `${Math.round(inf.disk_percent)}% (${fmtGiB(inf.disk_used)} / ${fmtGiB(inf.disk_total)})`;
    }
    return `
      <tr>
        <td>
          <a class="fleet-host-link" href="${escapeHtml(n.url || '#')}" target="_blank" rel="noopener" title="新しいタブで開く">${escapeHtml(n.hostname)}</a>
          ${n.is_self ? '<span class="badge badge-other" style="font-size:0.62rem;margin-left:0.3rem;">このPC</span>' : ''}
        </td>
        <td>${st}</td>
        <td>${cpu}</td>
        <td>${mem}</td>
        <td>${disk}</td>
        <td>${pinBtn}</td>
      </tr>`;
  }).join('');
  container.innerHTML = `
    <table class="proc-table">
      <thead>
        <tr><th>ホスト名</th><th>状態</th><th>CPU使用率・温度</th><th>メモリ使用率</th><th>ディスク使用量</th><th>操作</th></tr>
      </thead>
      <tbody>${rows}</tbody>
    </table>`;
}

async function pinFleetNode(idx) {
  const n = fleetNodes[idx];
  if (!n) return;
  try {
    const resp = await fetch('/api/fleet/pin', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ key: n.key, fqdn: n.fqdn, hostname: n.hostname, ips: n.ips }),
    });
    const data = await resp.json();
    showStatus(data.message || 'ピン留めしました', data.success !== false ? 'success' : 'error');
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
  refreshFleetView();
}

async function unpinFleetNode(key) {
  try {
    const resp = await fetch('/api/fleet/unpin', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ key }),
    });
    const data = await resp.json();
    showStatus(data.message || 'ピン留めを解除しました', data.success !== false ? 'success' : 'error');
  } catch (e) {
    showStatus(`エラー: ${e.message}`, 'error');
  }
  refreshFleetView();
}

function refreshFleetView() {
  const dn = key => fleetNodes.find(n => n.key === key);
  fetch('/api/fleet/pins', { cache: 'no-store' })
    .then(r => { if (!r.ok) throw new Error('HTTP ' + r.status); return r.json(); })
    .then(data => {
      const pinnedKeys = new Set((data.pins || []).map(p => p.key));
      fleetNodes.forEach(n => { n.pinned = pinnedKeys.has(n.key); });
      renderFleetDetect();
    })
    .catch((e) => { console.error('Fleet pins refresh error:', e); });
  loadFleetPins();
}

// --- Init ---
document.addEventListener('DOMContentLoaded', () => {
  // SelfRDP同時表示の右ペイン用: ?view=remotedesktop のときはサイドバーを隠し、
  // 「リモート操作」タブだけを表示する (接続UI・入力処理は通常の画面表示と同一)。
  if (new URLSearchParams(location.search).get('view') === 'remotedesktop') {
    document.body.classList.add('rdp-embed');
    switchTab('remotedesktop');
    return;
  }
  loadDashboard();
  loadFleetSettings();
  restartFleetTimer();

  // 非表示中の更新を停止している場合、再表示したタイミングで即時更新
  document.addEventListener('visibilitychange', () => {
    if (!document.hidden && currentTab === 'fleet' && fleetSettings.pauseHidden) {
      loadFleetPins();
    }
  });

  refreshInterval = setInterval(() => {
    if (currentTab === 'dashboard') loadDashboard();
  }, 5000);
});

