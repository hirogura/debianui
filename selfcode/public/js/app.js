const App = (() => {
  const $ = (id) => document.getElementById(id);
  const els = {
    workspaceLabel: $("workspace-label"),
    tree: $("tree"),
    tabs: $("tabs"),
    editorHost: $("editor-host"),
    emptyState: $("empty-state"),
    showHidden: $("show-hidden"),
    sidebar: $("sidebar"),
    main: $("main"),
    layout: $("layout"),
    terminal: $("terminal"),
    terminalWorkspace: $("terminal-workspace"),
    memoPanel: $("memo-panel"),
    github: $("github"),
    memo: $("memo"),
    memoInput: $("memo-input"),
  };

  let workspace = "";
  let containerInfo = null; // { name, runtime } | null
  let termUser = "root"; // ホスト側ターミナルの既定ユーザー（/api/status から取得）
  let termIsRoot = false; // サーバーが root で動いているか（root のときのみユーザー切替可能）
  let rootMode = false; // root モード（ON で opencode/cline/freebuff/agy/copilot を root で実行）
  let editor = null;
  const docs = new Map();
  const models = new Map();
  let activePath = null;
  let selectedDir = "";
  // エクスプローラで展開中のフォルダ（リロード後も復元する）
  const expandedDirs = new Set();

  function treeStateKey() {
    return "selfcode.treeExpanded:" + (workspace || "root");
  }

  function saveTreeState() {
    try {
      localStorage.setItem(treeStateKey(), JSON.stringify(Array.from(expandedDirs)));
    } catch {}
  }

  function loadTreeState() {
    expandedDirs.clear();
    try {
      const data = JSON.parse(localStorage.getItem(treeStateKey()));
      if (Array.isArray(data)) for (const p of data) expandedDirs.add(String(p));
    } catch {}
  }

  const EXT_LANG = {
    js: "javascript", mjs: "javascript", cjs: "javascript", jsx: "javascript",
    ts: "typescript", tsx: "typescript", mts: "typescript", cts: "typescript",
    json: "json", jsonc: "json", html: "html", htm: "html", css: "css", scss: "scss", less: "less",
    md: "markdown", py: "python", rb: "ruby", go: "go", rs: "rust", java: "java", kt: "kotlin",
    cs: "csharp", cpp: "cpp", cc: "cpp", c: "c", h: "c", hpp: "cpp", php: "php", sql: "sql",
    xml: "xml", svg: "xml", sh: "shell", bash: "shell", zsh: "shell", yaml: "yaml", yml: "yaml",
    toml: "ini", ini: "ini", conf: "ini", vue: "html", svelte: "html", dockerfile: "dockerfile",
  };

  function langOf(p) {
    const base = p.split("/").pop();
    if (base === "Dockerfile") return "dockerfile";
    if (base === "Makefile") return "makefile";
    const ext = base.includes(".") ? base.split(".").pop().toLowerCase() : "";
    return EXT_LANG[ext] || "plaintext";
  }

  // エクスプローラでクリックしたファイルが画像ならモーダルでプレビューする
  const IMAGE_MIME = {
    png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif",
    webp: "image/webp", bmp: "image/bmp", svg: "image/svg+xml", ico: "image/x-icon", avif: "image/avif",
  };

  function imageMimeOf(p) {
    const base = String(p || "").split("/").pop() || "";
    const ext = base.includes(".") ? base.split(".").pop().toLowerCase() : "";
    return IMAGE_MIME[ext] || null;
  }

  function toast(msg, isErr) {
    let t = $("toast");
    if (!t) {
      t = document.createElement("div");
      t.id = "toast";
      document.body.appendChild(t);
    }
    t.textContent = msg;
    t.classList.toggle("err", !!isErr);
    t.style.opacity = "1";
    clearTimeout(t._h);
    t._h = setTimeout(() => (t.style.opacity = "0"), 2500);
  }

  function relPath(p) {
    if (!p) return p;
    if (p.startsWith(workspace)) return p.slice(workspace.length).replace(/^\/+/, "");
    return p;
  }

  window.App = {
    onFileChanged: (f) => {
      const rel = relPath(f);
      const doc = docs.get(rel);
      if (doc && !doc.dirty && doc.kind === "text") loadIntoModel(rel, false);
    },
    onSessionIdle: () => {
      refreshTree();
      for (const [path, doc] of Array.from(docs)) {
        if (doc && !doc.dirty && doc.kind === "text") {
          API.readFile(path)
            .then((data) => {
              if (data.type === "text" && data.content !== doc.model.getValue()) loadIntoModel(path, false);
            })
            .catch(() => {});
        }
      }
    },
    openFile: (p) => openFile(relPath(p)),
    openTerminalAt: (p) => openTerminalAt(p || ""),
    revealInExplorer: (p) => revealInExplorer(p || ""),
    // GitHub パネルの Term ボタン用: ターミナルで開き、エクスプローラもそのフォルダへ移動する
    openFolderAt: (p) => openFolderAt(p || ""),
    // 共通通知 API（トースト＋OS通知＋タイトル点滅＋着信音）
    notify: (title, body) => browserNotify(title, body),
  };

  async function openFile(path) {
    if (!path) return;
    const imageMime = imageMimeOf(path);
    if (imageMime) {
      await showImageModal(path, imageMime);
      return;
    }
    // エディタを隠しているときにファイルを開いたら、エディタを表示し直す
    if (els.editorHost.classList.contains("hidden")) setEditorPanelVisible(true);
    const existing = docs.get(path);
    if (existing) {
      activateTab(path);
      return;
    }
    let data;
    try {
      data = await API.readFile(path);
    } catch (e) {
      toast(e.message, true);
      return;
    }
    if (data.type === "binary") {
      toast("バイナリファイルは表示できません", true);
      return;
    }
    const model = monaco.editor.createModel(data.content || "", langOf(path));
    models.set(path, model);
    docs.set(path, { path, kind: "text", dirty: false, model });
    addTab(path);
    activateTab(path);
    selectTreeNode(path);
  }

  let imageObjectUrl = null;
  let imageLoadSeq = 0;

  function closeImageModal() {
    imageLoadSeq++;
    const modal = $("image-modal");
    if (modal) modal.classList.add("hidden");
    const img = $("image-modal-img");
    if (img) {
      img.removeAttribute("src");
      img.hidden = true;
    }
    const loading = $("image-modal-loading");
    if (loading) loading.hidden = true;
    if (imageObjectUrl) {
      URL.revokeObjectURL(imageObjectUrl);
      imageObjectUrl = null;
    }
  }

  async function showImageModal(path, mime) {
    const modal = $("image-modal");
    if (!modal) return;
    const img = $("image-modal-img");
    const loading = $("image-modal-loading");
    const title = $("image-modal-title");
    const seq = ++imageLoadSeq;
    if (title) title.textContent = path.split("/").pop() || path;
    if (img) {
      img.removeAttribute("src");
      img.hidden = true;
    }
    if (loading) loading.hidden = false;
    modal.classList.remove("hidden");
    selectTreeNode(path);
    try {
      const buf = await API.readFileRaw(path);
      if (seq !== imageLoadSeq) return; // 別の画像が開かれた／閉じられた場合は破棄
      if (imageObjectUrl) URL.revokeObjectURL(imageObjectUrl);
      imageObjectUrl = URL.createObjectURL(new Blob([buf], { type: mime }));
      if (img) {
        img.src = imageObjectUrl;
        img.hidden = false;
      }
      if (loading) loading.hidden = true;
    } catch (e) {
      if (seq !== imageLoadSeq) return;
      closeImageModal();
      toast("画像を読み込めませんでした: " + e.message, true);
    }
  }

  async function loadIntoModel(path, markClean) {
    try {
      const data = await API.readFile(path);
      if (data.type !== "text") return;
      const model = models.get(path);
      if (!model) return;
      const prev = model.getValue();
      const cur = model.getAlternativeVersionId();
      model.setValue(data.content || "");
      const doc = docs.get(path);
      if (doc) doc.dirty = false;
      if (markClean) updateTab(path);
      if (prev !== data.content) toast("ファイルが更新されました: " + path);
      void cur;
    } catch (e) {
      toast(e.message, true);
    }
  }

  function currentDoc() {
    return activePath ? docs.get(activePath) : null;
  }

  async function saveDoc(path) {
    const doc = docs.get(path);
    if (!doc || doc.kind !== "text") return;
    const content = doc.model.getValue();
    try {
      await API.writeFile(path, content);
      doc.dirty = false;
      updateTab(path);
      toast("保存しました: " + path);
    } catch (e) {
      toast(e.message, true);
    }
  }

  function addTab(path) {
    const tab = document.createElement("div");
    tab.className = "tab";
    tab.dataset.path = path;
    const name = document.createElement("span");
    name.textContent = path.split("/").pop();
    const close = document.createElement("span");
    close.className = "close";
    close.textContent = "×";
    close.onclick = (e) => {
      e.stopPropagation();
      closeTab(path);
    };
    const dot = document.createElement("span");
    dot.className = "dirty-dot";
    dot.textContent = "●";
    dot.onclick = (e) => {
      e.stopPropagation();
      saveDoc(path);
    };
    tab.append(name, dot, close);
    tab.onclick = () => activateTab(path);
    els.tabs.appendChild(tab);
  }

  function updateTab(path) {
    const tab = els.tabs.querySelector(`.tab[data-path="${CSS.escape(path)}"]`);
    if (!tab) return;
    const doc = docs.get(path);
    tab.classList.toggle("dirty", doc && doc.dirty);
  }

  // エディタに開いているファイルが無いときだけ説明(空状態)を表示する。
  // ターミナルが上がってエディタ領域が狭いときは表示しない。
  function updateEmptyState() {
    if (activePath) {
      els.emptyState.style.display = "none";
      return;
    }
    els.emptyState.style.display = els.editorHost.clientHeight >= EMPTY_MIN_H ? "flex" : "none";
  }

  function activateTab(path) {
    activePath = path;
    for (const t of els.tabs.querySelectorAll(".tab")) t.classList.toggle("active", t.dataset.path === path);
    const doc = docs.get(path);
    if (doc) {
      editor.setModel(doc.model);
      updateEmptyState();
    }
  }

  async function closeTab(path) {
    const doc = docs.get(path);
    if (!doc) return;
    if (doc.dirty && !confirm(`「${path}」は未保存です。閉じますか？`)) return;
    docs.delete(path);
    const model = models.get(path);
    if (model) model.dispose();
    models.delete(path);
    const tab = els.tabs.querySelector(`.tab[data-path="${CSS.escape(path)}"]`);
    if (tab) tab.remove();
    if (activePath === path) {
      const remaining = Array.from(docs.keys());
      if (remaining.length) activateTab(remaining[remaining.length - 1]);
      else {
        activePath = null;
        editor.setModel(null);
        updateEmptyState();
      }
    }
  }

  function renderTree() {
    els.tree.innerHTML = "";
    const rootName = containerInfo ? containerInfo.name : workspace === "/" ? "/" : workspace.split("/").filter(Boolean).pop() || "workspace";
    const { node: root, children: rootChildren } = nodeEl({ name: rootName, type: "dir", path: "" }, 0);
    root.classList.add("expanded");
    els.tree.appendChild(root);
    els.tree.appendChild(rootChildren);
    populate("", rootChildren, 1);
  }

  function populate(dirPath, container, depth) {
    API.tree(dirPath, els.showHidden.checked)
      .then((res) => {
        if (res.entries.length === 0) {
          const empty = document.createElement("div");
          empty.className = "tree-node";
          empty.style.paddingLeft = 10 + depth * 14 + "px";
          empty.textContent = "(empty)";
          empty.style.color = "var(--fg-dim)";
          container.appendChild(empty);
          return;
        }
        for (const e of res.entries) {
          const { node, children } = nodeEl(e, depth);
          container.appendChild(node);
          container.appendChild(children);
          // 保存済みの展開状態を復元する（展開中だったフォルダは子を読み込んで開いた状態にする）
          if (e.type === "dir" && expandedDirs.has(e.path)) {
            node.classList.add("expanded");
            populate(e.path, children, depth + 1);
          }
        }
      })
      .catch((err) => toast(err.message, true));
  }

  function nodeEl(entry, depth) {
    const pad = 10 + depth * 14;
    const node = document.createElement("div");
    node.className = "tree-node " + entry.type;
    node.dataset.path = entry.path;
    node.style.paddingLeft = pad + "px";
    const children = document.createElement("div");
    children.className = "tree-children";
    if (entry.type === "dir") {
      const caret = document.createElement("span");
      caret.className = "caret";
      caret.textContent = "▸";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = entry.name;
      node.append(caret, name);
      node.onclick = (e) => {
        e.stopPropagation();
        node.classList.toggle("expanded");
        if (node.classList.contains("expanded")) {
          expandedDirs.add(entry.path);
          if (children.childElementCount === 0) populate(entry.path, children, depth + 1);
        } else {
          expandedDirs.delete(entry.path);
        }
        saveTreeState();
      };
      node.oncontextmenu = (e) => {
        e.preventDefault();
        e.stopPropagation();
        showMenu(e.clientX, e.clientY, { type: "dir", path: entry.path });
      };
    } else {
      const icon = document.createElement("span");
      icon.className = "icon";
      icon.textContent = "•";
      const name = document.createElement("span");
      name.className = "name";
      name.textContent = entry.name;
      node.append(icon, name);
      node.onclick = (e) => {
        e.stopPropagation();
        openFile(entry.path);
      };
      node.oncontextmenu = (e) => {
        e.preventDefault();
        e.stopPropagation();
        showMenu(e.clientX, e.clientY, { type: "file", path: entry.path, dir: dirOf(entry.path) });
      };
    }
    return { node, children };
  }

  function dirOf(p) {
    return p.includes("/") ? p.slice(0, p.lastIndexOf("/")) : "";
  }

  function selectTreeNode(path) {
    for (const n of els.tree.querySelectorAll(".tree-node")) {
      n.classList.toggle("selected", n.dataset.path === path);
    }
  }

  function ctxMenuEl() {
    let m = $("ctx-menu");
    if (!m) {
      m = document.createElement("div");
      m.id = "ctx-menu";
      document.body.appendChild(m);
    }
    return m;
  }

  function showMenu(x, y, target) {
    const menu = ctxMenuEl();
    menu.innerHTML = "";
    const items = [];
    if (target.type === "file") {
      items.push({ label: "ターミナルで開く", act: () => openTerminalAt(target.dir) });
      items.push({ label: "開く", act: () => openFile(target.path) });
      items.push({ label: "リネーム", act: () => rename(target.path, target.dir) });
      items.push({ sep: true });
      items.push({ label: "ここで opencode", act: () => openOpencodeAt(target.dir) });
      items.push({ label: "ここで cline", act: () => openClineAt(target.dir) });
      items.push({ label: "ここで kilo", act: () => openKiloAt(target.dir) });
      items.push({ label: "ここで freebuff", act: () => openFreebuffAt(target.dir) });
      items.push({ label: "ここで agy", act: () => openAgyAt(target.dir) });
      items.push({ label: "ここで Copilot", act: () => openCopilotAt(target.dir) });
      items.push({ label: "パスをコピー", act: () => copyPath(target.path) });
      items.push({ sep: true });
      items.push({ label: "アップロード", act: () => uploadFiles(target.dir) });
      items.push({ label: "ダウンロード", act: () => download(target.path) });
      items.push({ label: "削除", act: () => remove(target.path), danger: true });
    } else {
      items.push({ label: "ターミナルで開く", act: () => openTerminalAt(target.path) });
      items.push({ label: "ファイル作成", act: () => createFile(target.path) });
      items.push({ label: "フォルダ作成", act: () => createFolder(target.path) });
      items.push({ sep: true });
      items.push({ label: "ここで opencode", act: () => openOpencodeAt(target.path) });
      items.push({ label: "ここで cline", act: () => openClineAt(target.path) });
      items.push({ label: "ここで kilo", act: () => openKiloAt(target.path) });
      items.push({ label: "ここで freebuff", act: () => openFreebuffAt(target.path) });
      items.push({ label: "ここで agy", act: () => openAgyAt(target.path) });
      items.push({ label: "ここで Copilot", act: () => openCopilotAt(target.path) });
      items.push({ label: "パスをコピー", act: () => copyPath(target.path) });
      items.push({ sep: true });
      items.push({ label: "アップロード", act: () => uploadFiles(target.path) });
      items.push({ label: containerInfo ? "ダウンロード (tar.gz)" : "ダウンロード (ZIP)", act: () => downloadDir(target.path) });
      items.push({ label: "リネーム", act: () => rename(target.path, dirOf(target.path)) });
      items.push({ label: "削除", act: () => remove(target.path), danger: true });
    }
    for (const it of items) {
      if (it.sep) {
        menu.appendChild(document.createElement("hr"));
        continue;
      }
      const b = document.createElement("button");
      b.textContent = it.label;
      if (it.danger) b.classList.add("danger");
      b.onclick = () => {
        closeMenu();
        it.act();
      };
      menu.appendChild(b);
    }
    menu.style.display = "block";
    menu.style.visibility = "hidden";
    menu.style.left = "0px";
    menu.style.top = "0px";

    const menuRect = menu.getBoundingClientRect();
    const menuW = menuRect.width;
    const menuH = menuRect.height;
    const pad = 8;

    let posX = x;
    let posY = y;

    // 画面下部ではみ出る場合は上に向けて表示
    if (y + menuH > window.innerHeight - pad) {
      posY = Math.max(pad, y - menuH);
    }

    // 画面右端ではみ出る場合は左側に調整
    if (posX + menuW > window.innerWidth - pad) {
      posX = Math.max(pad, window.innerWidth - menuW - pad);
    }

    menu.style.left = posX + "px";
    menu.style.top = posY + "px";
    menu.style.visibility = "visible";
    menu._close = () => closeMenu();
    setTimeout(() => document.addEventListener("click", menu._close, { once: true }), 0);
  }

  function closeMenu() {
    const m = ctxMenuEl();
    m.style.display = "none";
    document.removeEventListener("click", m._close);
  }

  function createFile(dirPath) {
    const name = prompt("ファイル名", "untitled.txt");
    if (!name) return;
    const p = (dirPath ? dirPath + "/" : "") + name;
    API.writeFile(p, "")
      .then(() => {
        refreshTree();
        openFile(p);
      })
      .catch((e) => toast(e.message, true));
  }

  function createFolder(dirPath) {
    const name = prompt("フォルダ名", "newfolder");
    if (!name) return;
    const p = (dirPath ? dirPath + "/" : "") + name;
    API.mkdir(p)
      .then(refreshTree)
      .catch((e) => toast(e.message, true));
  }

  function rename(from, dirPath) {
    const cur = from.split("/").pop();
    const name = prompt("新しい名前", cur);
    if (!name || name === cur) return;
    const to = (dirPath ? dirPath + "/" : "") + name;
    API.rename(from, to)
      .then(() => {
        refreshTree();
        const doc = docs.get(from);
        if (doc) {
          const model = models.get(from);
          models.delete(from);
          docs.delete(from);
          const tab = els.tabs.querySelector(`.tab[data-path="${CSS.escape(from)}"]`);
          if (tab) tab.dataset.path = to;
          if (model) models.set(to, model);
          docs.set(to, { ...doc, path: to });
          if (activePath === from) activePath = to;
        }
      })
      .catch((e) => toast(e.message, true));
  }

  function remove(path) {
    if (!confirm(`「${path}」を削除しますか？`)) return;
    API.remove(path)
      .then(() => {
        refreshTree();
        if (docs.has(path)) closeTab(path);
        for (const p of Array.from(docs.keys())) {
          if (p.startsWith(path + "/")) closeTab(p);
        }
      })
      .catch((e) => toast(e.message, true));
  }

  function download(path) {
    window.location = "/api/file?path=" + encodeURIComponent(path) + "&download=1";
  }

  function downloadDir(path) {
    window.location = "/api/file/zip?path=" + encodeURIComponent(path);
  }

  // ファイル選択ダイアログを開き、選んだファイルを指定フォルダにアップロードする
  function uploadFiles(dirPath) {
    const input = document.createElement("input");
    input.type = "file";
    input.multiple = true;
    input.onchange = async () => {
      const files = Array.from(input.files || []);
      if (!files.length) return;
      let ok = 0;
      for (const f of files) {
        try {
          await API.upload(dirPath, f.name, f);
          ok++;
        } catch (e) {
          toast(f.name + " のアップロードに失敗: " + e.message, true);
        }
      }
      if (ok) toast(ok + " 個のファイルをアップロードしました");
      refreshTree();
    };
    input.click();
  }

  function copyPath(path) {
    const abs = workspace === "/" ? "/" + path : workspace + "/" + path;
    copyText(abs)
      .then(() => toast("パスをコピーしました: " + abs))
      .catch(() => toast("コピーに失敗しました", true));
  }

  async function refreshTree() {
    // renderTree と同じ構造（ルートノード付き）で再構築する
    renderTree();
  }

  // 展開中のフォルダをすべて折りたたむ（ルート＝ワークスペース自体は常に展開表示のまま）
  function collapseAll() {
    expandedDirs.clear();
    saveTreeState();
    for (const n of els.tree.querySelectorAll(".tree-node.dir.expanded")) {
      if (n.dataset.path !== "") n.classList.remove("expanded");
    }
  }

  function setupMonaco() {
    window.MonacoEnvironment = {
      getWorkerUrl: (moduleId, label) => {
        const base = location.origin + "/monaco/";
        return (
          "data:text/javascript;charset=utf-8," +
          encodeURIComponent(
            "self.MonacoEnvironment={baseUrl:'" + base + "'};importScripts('" + base + "base/worker/workerMain.js');"
          )
        );
      },
    };
    require.config({ paths: { vs: "/monaco" } });
    require(["vs/editor/editor.main"], () => {
      monaco.editor.defineTheme("selfcode", {
        base: "vs-dark",
        inherit: true,
        rules: [
          { token: "comment", foreground: "8b949e" },
          { token: "keyword", foreground: "ff7b72" },
          { token: "string", foreground: "a5d6ff" },
          { token: "number", foreground: "79c0ff" },
          { token: "type", foreground: "ffa657" },
          { token: "identifier", foreground: "e6edf3" },
        ],
        colors: {
          "editor.background": "#0d1117",
          "editor.foreground": "#e6edf3",
          "editor.lineHighlightBackground": "#161b22",
          "editorLineNumber.foreground": "#484f58",
          "editorLineNumber.activeForeground": "#8b949e",
          "editorIndentGuide.background1": "#21262d",
          "editorCursor.foreground": "#2f81f7",
          "editor.selectionBackground": "#264f78",
        },
      });
      editor = monaco.editor.create(els.editorHost, {
        theme: "selfcode",
        fontFamily: "ui-monospace, SFMono-Regular, Menlo, Consolas, monospace",
        fontSize: 13,
        lineHeight: 20,
        minimap: { enabled: false },
        automaticLayout: true,
        tabSize: 2,
        scrollBeyondLastLine: false,
        renderWhitespace: "none",
        smoothScrolling: true,
        wordWrap: "off",
        renderLineHighlight: "line",
        padding: { top: 8 },
      });
      editor.addAction({
        id: "selfcode.save",
        label: "Save",
        keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS],
        run: () => saveDoc(activePath),
      });
      editor.onDidChangeModelContent(() => {
        const doc = currentDoc();
        if (doc && !doc.dirty) {
          doc.dirty = true;
          updateTab(doc.path);
        }
      });
      editor.onDidChangeCursorPosition(() => {
        if (activePath) selectTreeNode(activePath);
      });
    });
  }

  // ---- Terminal panes (分割対応) ----
  const termState = { root: null, focused: null, panes: new Map() };
  const TERM_LOG_MAX = 200000;
  const TERM_PLAIN_LOG_MAX = 65536;
  function appendPaneLog(pane, data) {
    if (!pane || typeof data !== "string" || !data) return;
    pane.log = (pane.log || "") + data;
    if (pane.log.length > TERM_LOG_MAX) pane.log = pane.log.slice(pane.log.length - TERM_LOG_MAX);
    // 通知判定用にANSI除去済みのテキストも保持する（生ログだと再描画のエスケープで
    // 末尾 4000 バイトがほぼ制御コードで埋まり、入力待ちの行を拾えなくなる）
    pane.plainLog = ((pane.plainLog || "") + stripAnsi(data)).slice(-TERM_PLAIN_LOG_MAX);
    pane.lastDataAt = Date.now();
    pane.waitNotified = false; // 新しい出力が来たら入力待ち通知をリセット
  }

  // ペインごとに安定した id を発行する（crypto.randomUUID は非セキュアコンテキストで使えないためフォールバック付き）
  function genPaneId() {
    if (window.crypto && crypto.randomUUID) return crypto.randomUUID();
    return "p-" + Date.now().toString(36) + "-" + Math.random().toString(36).slice(2, 10);
  }

  function displayDir(rel) {
    if (containerInfo) return rel ? "/" + rel : "/";
    if (rel) return workspace === "/" ? "/" + rel : workspace + "/" + rel;
    return workspace || "/";
  }

  function titleOf(pane) {
    const dir = displayDir(pane.cwd);
    if (containerInfo) return "📦" + containerInfo.name + " — " + dir;
    return (pane.user ? pane.user + "@" : "") + "bash — " + dir;
  }

  function setPaneTitle(pane) {
    if (pane && pane.titleEl) pane.titleEl.textContent = titleOf(pane);
  }

  function updateAllTitles() {
    for (const p of termState.panes.values()) setPaneTitle(p);
  }

  function createPane(cwd, id, user) {
    const pane = {
      id: id || genPaneId(),
      cwd: cwd || "",
      user: user || (rootMode ? "root" : termUser),
      term: null,
      fit: null,
      ws: null,
      outbox: [],
      wsGen: 0,
      running: false,
      closed: false,
      node: null,
      el: null,
      host: null,
      titleEl: null,
      log: "",
      plainLog: "",
    };
    termState.panes.set(pane.id, pane);
    return pane;
  }

  function paneNode(pane) {
    return { kind: "pane", pane, parent: null, el: null };
  }

  function splitNode(kind, a, b) {
    return { kind, children: [a, b], parent: null, el: null, divEl: null };
  }

  function firstPaneIn(node) {
    if (!node) return null;
    if (node.kind === "pane") return node.pane;
    for (const c of node.children) {
      const p = firstPaneIn(c);
      if (p) return p;
    }
    return null;
  }

  function activePane() {
    if (termState.focused && !termState.focused.closed) return termState.focused;
    return firstPaneIn(termState.root);
  }

  // 必要ならターミナル内のスクロールだけ調整する。
  // layout は自動スクロールしない（左端の幅調整用区切り線を常に掴めるようにするため。
  // はみ出した分は利用者が横スクロールして表示する）。
  function revealPane(pane) {
    if (!pane || !pane.el) return;
    const sc = els.terminalWorkspace;
    if (!sc) return;
    const pr = pane.el.getBoundingClientRect();
    const wr = sc.getBoundingClientRect();
    if (pr.left < wr.left) sc.scrollLeft -= (wr.left - pr.left) + 8;
    else if (pr.right > wr.right) sc.scrollLeft += (pr.right - wr.right) + 8;
  }

  function focusPane(pane) {
    if (!pane || pane.closed) return;
    termState.focused = pane;
    for (const p of termState.panes.values()) {
      if (p.el) p.el.classList.toggle("focused", p === pane);
    }
    try { pane.term && pane.term.focus(); } catch {}
    revealPane(pane);
    updateFreebuffBtn();
  }

  function buildPaneDom(pane) {
    const el = document.createElement("div");
    el.className = "term-pane";
    const head = document.createElement("div");
    head.className = "term-pane-head";
    const title = document.createElement("span");
    title.className = "term-pane-title";
    const actions = document.createElement("div");
    actions.className = "term-pane-actions";
    const saveMdBtn = document.createElement("button");
    saveMdBtn.className = "btn small save-md-pane";
    saveMdBtn.textContent = "md保存";
    saveMdBtn.title = "このターミナルの内容を terminalmd/日付-連番.md に保存";
    const userBtn = document.createElement("button");
    userBtn.className = "btn small user-pane";
    userBtn.title = "ターミナルのユーザーを切り替える";
    const reset = document.createElement("button");
    reset.className = "btn small reset-pane";
    // ターミナルウィンドウのツールバーと同じゴミ箱アイコン（＝このターミナルを閉じる）
    reset.innerHTML = '<svg class="ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><line x1="10" y1="11" x2="10" y2="17"/><line x1="14" y1="11" x2="14" y2="17"/></svg>';
    reset.title = "このターミナルを閉じる";
    actions.append(saveMdBtn, userBtn, reset);
    head.append(title, actions);
    const host = document.createElement("div");
    host.className = "term-pane-host";
    // 右端のハンドル（ここを右へドラッグすると、このペインだけが広がる）
    const edge = document.createElement("div");
    edge.className = "term-pane-edge";
    edge.title = "右へドラッグでこのターミナルを広げる／左へで狭める";
    el.append(head, host, edge);
    pane.el = el;
    pane.host = host;
    pane.titleEl = title;
    if (pane.node) pane.node.el = el;
    el.addEventListener("mousedown", (e) => { if (e.button === 0) focusPane(pane); });
    edge.addEventListener("pointerdown", (e) => startPaneResize(pane, e));
    saveMdBtn.onclick = (e) => {
      e.stopPropagation();
      savePaneMd(pane);
    };
    userBtn.onclick = (e) => {
      e.stopPropagation();
      toggleTermUser(pane);
    };
    reset.onclick = (e) => {
      e.stopPropagation();
      // ゴミ箱 = このターミナルを閉じる。最後の1ペインならウィンドウのゴミ箱と同じ処理（リセットして閉じる）。
      if (termState.panes.size <= 1) {
        resetAndCloseTerminal();
        return;
      }
      closePane(pane);
    };
    setPaneTitle(pane);
    updateUserBtn(pane);
    return el;
  }

  // ユーザー切替ボタンの表示・ラベルを更新する（コンテナ内や非 root では非表示）
  function updateUserBtn(pane) {
    const btn = pane.el && pane.el.querySelector(".term-pane-actions .user-pane");
    if (!btn) return;
    const show = !containerInfo && termIsRoot;
    btn.style.display = show ? "" : "none";
    btn.classList.toggle("root", show && pane.user === "root");
    if (show) btn.textContent = otherTermUser(pane);
  }

  function updateAllUserBtns() {
    for (const p of termState.panes.values()) updateUserBtn(p);
  }

  // 現在のユーザーと反対側のユーザー（root ⇔ 既定ユーザー）
  function otherTermUser(pane) {
    return pane.user === "root" ? termUser : "root";
  }

  // ユーザーを切り替えてターミナルを再起動する
  function toggleTermUser(pane) {
    if (!pane || pane.closed || containerInfo || !termIsRoot) return;
    const target = otherTermUser(pane);
    pane.user = target;
    sendPane(pane, { type: "user", user: target, cwd: pane.cwd });
    setPaneTitle(pane);
    updateUserBtn(pane);
    saveTermState();
  }

  function openPaneTerminal(pane) {
    const Terminal = window.Terminal;
    if (!Terminal) return;
    const term = new Terminal({ cursorBlink: true, fontSize: 13, fontFamily: "ui-monospace, Menlo, Consolas, monospace", scrollback: 5000 });
    let fit = null;
    if (window.FitAddon) {
      fit = new window.FitAddon.FitAddon();
      term.loadAddon(fit);
    }
    term.open(pane.host);
    pane.term = term;
    pane.fit = fit;
    term.onData((d) => sendPane(pane, { type: "input", data: d }));
    term.onResize(({ cols, rows }) => sendPane(pane, { type: "resize", cols, rows }));
    term.onBinary && term.onBinary((d) => sendPane(pane, { type: "input", data: d }));
    term.attachCustomKeyEventHandler && term.attachCustomKeyEventHandler((e) => {
      if (e.ctrlKey && e.key === "c" && term.hasSelection()) {
        copySelection(term);
        return false;
      }
      return true;
    });
    pane.host.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      const sel = term.getSelection();
      if (sel) {
        copyText(sel).then(() => toast("コピーしました", false)).catch(() => toast("コピーに失敗しました", true));
      } else {
        navigator.clipboard
          .readText()
          .then((t) => term.paste(t))
          .catch(() => toast("貼り付けられませんでした", true));
      }
    });
    connectPaneWs(pane);
  }

  function wsUrl(pane) {
    const params = new URLSearchParams();
    if (pane.cwd) params.set("cwd", pane.cwd);
    if (pane.user && pane.user !== termUser) params.set("user", pane.user);
    params.set("id", pane.id);
    return (location.protocol === "https:" ? "wss://" : "ws://") + location.host + "/terminal?" + params.toString();
  }

  function connectPaneWs(pane) {
    if (pane.closed) return;
    const gen = ++pane.wsGen;
    if (pane.ws) { try { pane.ws.close(); } catch {} }
    const ws = new WebSocket(wsUrl(pane));
    pane.ws = ws;
    ws.onopen = () => {
      if (pane.closed || gen !== pane.wsGen) return;
      // 画面をクリアしてから、サーバーが保持している出力（初回はウェルカム、以降は履歴）を描画する
      try { pane.term.reset(); } catch {}
      fitPane(pane);
      flushPane(pane);
      if (termState.focused === pane) { try { pane.term.focus(); } catch {} }
    };
    ws.onmessage = (e) => {
      if (pane.closed || gen !== pane.wsGen) return;
      try {
        const msg = JSON.parse(e.data);
        if (msg.type === "data") {
          appendPaneLog(pane, msg.data);
          pane.term.write(msg.data);
        }
        else if (msg.type === "state") {
          // 再接続時に実行中のコマンド（freebuff など）を復元する
          pane.running = !!msg.cmd;
          pane.runningCmd = msg.cmd || "";
          pane.lastDataAt = Date.now();
          pane.waitNotified = false;
          updateFreebuffBtn();
        } else if (msg.type === "exit") {
          const exitCmd = pane.runningCmd || "";
          pane.term.write("\r\n\x1b[90m[process exited]\x1b[0m\r\n");
          pane.running = false;
          pane.runningCmd = "";
          updateFreebuffBtn();
          notifyPaneExit(pane, exitCmd, msg.code);
        } else if (msg.type === "started") {
          pane.running = true;
          pane.runningCmd = msg.cmd || "";
          pane.lastDataAt = Date.now();
          pane.waitNotified = false;
          updateFreebuffBtn();
          if (msg.cmd === "freebuff" || msg.cmd === "cline" || msg.cmd === "kilo" || msg.cmd === "agy" || msg.cmd === "copilot") {
            const label = msg.cmd === "freebuff" ? "freebuff" : msg.cmd === "cline" ? "cline" : msg.cmd === "kilo" ? "kilo" : msg.cmd === "copilot" ? "GitHub Copilot CLI" : "agy (Antigravity CLI)";
            pane.term.reset();
            pane.term.write(
              msg.installing
                ? "\r\n\x1b[90m— " + label + " が未インストールです。インストールを確認します… —\x1b[0m\r\n"
                : "\r\n\x1b[90m— " + label + " (Ctrl+C で終了、終了後はターミナルに戻ります) —\x1b[0m\r\n"
            );
            fitPane(pane);
            pane.term.focus();
          }
        } else if (msg.type === "reset") {
          pane.term.reset();
          fitPane(pane);
          if (termState.focused === pane) pane.term.focus();
        }
      } catch {}
    };
    ws.onclose = () => {
      if (pane.closed || gen !== pane.wsGen) return;
      try { pane.term.write("\r\n\x1b[31m[接続が切れました。再接続します…]\x1b[0m\r\n"); } catch {}
      setTimeout(() => connectPaneWs(pane), 2000);
    };
  }

  function flushPane(pane) {
    if (!pane.ws || pane.ws.readyState !== 1) return;
    while (pane.outbox.length) {
      const m = pane.outbox[0];
      try { pane.ws.send(JSON.stringify(m)); pane.outbox.shift(); } catch { break; }
    }
  }

  function sendPane(pane, msg) {
    if (!pane) return;
    pane.outbox.push(msg);
    flushPane(pane);
  }

  function splitPane(pane) {
    if (!pane || pane.closed || !pane.node) return;
    // ターミナルはエディタ右側の横一列に並べる。新しいペインは常に列の右端に追加し、
    // 画面に収まらなければワークスペースを横スクロールして表示する。
    const oldRoot = termState.root;
    if (!oldRoot) return;
    const dir = "row";
    // 新しいペインは元のペインの cwd・ユーザーを引き継ぐ
    const newPane = createPane(pane.cwd, undefined, pane.user);
    const newNode = paneNode(newPane);
    newPane.node = newNode;
    const wrap = splitNode(dir, oldRoot, newNode);
    oldRoot.parent = wrap;
    newNode.parent = wrap;
    termState.root = wrap;
    const wrapEl = document.createElement("div");
    wrapEl.className = "term-split-row";
    const div = document.createElement("div");
    div.className = "term-divider";
    wrap.el = wrapEl;
    wrap.divEl = div;
    buildPaneDom(newPane);
    openPaneTerminal(newPane);
    oldRoot.el.replaceWith(wrapEl);
    wrapEl.append(oldRoot.el, div, newPane.el);
    initDivider(div, wrapEl, dir);
    updateCloseButtons();
    focusPane(newPane);
    saveTermState();
    requestAnimationFrame(() => { fitAll(); revealPane(newPane); });
  }

  function closePane(pane) {
    if (!pane || pane.closed) return;
    if (termState.panes.size <= 1) return;
    pane.closed = true;
    // サーバー側のプロセスを明示的に終了してから切断する（切断だけではプロセスが残るため）
    sendPane(pane, { type: "kill" });
    try { pane.ws && pane.ws.close(); } catch {}
    try { pane.term && pane.term.dispose(); } catch {}
    termState.panes.delete(pane.id);
    if (termState.focused === pane) termState.focused = null;
    const node = pane.node;
    const parent = node.parent;
    if (!parent) { termState.root = null; updateCloseButtons(); return; }
    const i = parent.children.indexOf(node);
    const sibling = parent.children[i === 0 ? 1 : 0];
    const gp = parent.parent;
    if (node.el) node.el.remove();
    if (parent.divEl) parent.divEl.remove();
    if (parent.el) parent.el.replaceWith(sibling.el);
    sibling.parent = gp;
    if (gp) {
      const gi = gp.children.indexOf(parent);
      if (gi >= 0) gp.children[gi] = sibling;
    } else {
      termState.root = sibling;
    }
    updateCloseButtons();
    saveTermState();
    const next = firstPaneIn(sibling);
    if (next) focusPane(next);
    requestAnimationFrame(fitAll);
  }

  function updateCloseButtons() {
    const single = termState.panes.size <= 1;
    for (const p of termState.panes.values()) {
      const btn = p.el && p.el.querySelector(".term-pane-actions .reset-pane");
      if (btn) btn.disabled = single;
    }
  }

  // xterm のバッファからテキストを取り出す。
  // TUI（opencode 等）は単語や文字ごとにカーソル移動を伴って描画されるため、
  // 生ログを ANSI 除去するだけでは画面の文章がバラバラになる。表示中の画面を
  // そのまま読むことで、TUI でも通常シェルでも見えている内容を正しく保存できる。
  function terminalText(pane) {
    const term = pane && pane.term;
    const buffers = term && term.buffer;
    if (!buffers || !buffers.active) return stripAnsi(pane.log || "");
    const buf = buffers.active;
    const isAlt = buffers.alternate === buf;
    // alternate バッファは表示領域だけ、通常バッファはスクロールバック込みの全行
    const start = isAlt ? buf.viewportY : 0;
    const end = isAlt ? Math.min(buf.length, start + term.rows) : buf.length;
    const lines = [];
    for (let i = start; i < end; i++) {
      const line = buf.getLine(i);
      lines.push(line ? line.translateToString(true).replace(/[\s\u00a0]+$/, "") : "");
    }
    while (lines.length && !lines[0].trim()) lines.shift();
    while (lines.length && !lines[lines.length - 1].trim()) lines.pop();
    return lines.join("\n");
  }

  // このペインの表示内容をテキストにして terminalmd/日付-連番.md に保存する
  async function savePaneMd(pane) {
    if (!pane || pane.closed) return;
    const btn = pane.el && pane.el.querySelector(".term-pane-actions .save-md-pane");
    const text = terminalText(pane).replace(/\r/g, "").trimEnd() + "\n";
    if (!text.trim()) {
      toast("保存するターミナル出力がありません", true);
      return;
    }
    if (btn) btn.disabled = true;
    try {
      const res = await API.terminal.saveMd(text);
      toast("保存しました: " + (res && res.name ? res.name : "terminalmd"), false);
    } catch (e) {
      toast("保存に失敗しました: " + (e && e.message ? e.message : e), true);
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  // ゴミ箱ボタンの処理: ターミナルをリセットしてウィンドウを閉じる（最後の1ペインのゴミ箱も同じ処理を使う）
  function resetAndCloseTerminal() {
    refreshTerminal();
    hideTerminalPanel();
  }

  // ターミナルウィンドウをリフレッシュする（全ペインのプロセスを終了し、分割を解除して初期状態の1ペインに戻す）
  function refreshTerminal() {
    for (const p of Array.from(termState.panes.values())) {
      p.closed = true; // 切断時の自動再接続を防ぐ
      sendPane(p, { type: "kill" });
      try { p.ws && p.ws.close(); } catch {}
      try { p.term && p.term.dispose(); } catch {}
    }
    termState.panes.clear();
    termState.root = null;
    termState.focused = null;
    els.terminalWorkspace.innerHTML = "";
    // 初期状態（ルート、既定ユーザー）の1ペインを作り直す
    const pane = createPane("");
    const node = paneNode(pane);
    termState.root = node;
    pane.node = node;
    buildPaneDom(pane);
    els.terminalWorkspace.appendChild(pane.el);
    openPaneTerminal(pane);
    focusPane(pane);
    updateCloseButtons();
    saveTermState();
    requestAnimationFrame(fitAll);
    toast("ターミナルをリフレッシュしました", false);
  }

  // ペイン右端のハンドルで、そのペインだけを広げ／狭める
  function startPaneResize(pane, e) {
    if (!pane || !pane.el || !pane.el.isConnected) return;
    e.preventDefault();
    e.stopPropagation();
    const startX = e.clientX;
    const startW = pane.el.getBoundingClientRect().width;
    const onMove = (ev) => {
      const w = clamp(startW + (ev.clientX - startX), TERM_PANE_W_MIN, TERM_PANE_W_MAX);
      pane.el.style.flex = `0 0 ${w}px`;
      pane.el.style.width = w + "px";
      fitAll();
    };
    const onUp = () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      fitAll();
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
  }

  // ペイン間の線は見た目だけの区切り。幅調整は各ペイン右端のハンドルで行うためドラッグは受け付けない
  function initDivider(div) {
    div.style.pointerEvents = "none";
  }

  function setPaneCwd(pane, rel) {
    if (!pane) return;
    pane.cwd = rel || "";
    setPaneTitle(pane);
    sendPane(pane, { type: "cwd", cwd: pane.cwd });
    saveTermState();
  }

  function execPane(pane, cmd, args) {
    sendPane(pane, { type: "exec", cmd, cwd: pane.cwd, ...(Array.isArray(args) && args.length ? { args } : {}), ...(rootMode ? { root: true } : {}) });
  }

  const TERM_STATE_KEY = "selfcode.termPanes";
  const TERM_FOCUS_KEY = "selfcode.termFocused";
  const TERM_VISIBLE_KEY = "selfcode.termVisible";
  const MEMO_VISIBLE_KEY = "selfcode.memoVisible";
  const MEMO_W_KEY = "selfcode.memoWidth";

  // ペイン構成（分割・cwd・id）のシリアライズ（localStorage とサーバー共有の両方で使う）
  function serializeTermState() {
    const ser = (node) => {
      if (!node) return null;
      if (node.kind === "pane") return { k: "p", id: node.pane.id, cwd: node.pane.cwd, user: node.pane.user };
      return { k: node.kind === "row" ? "r" : "c", ch: node.children.map(ser) };
    };
    return { root: ser(termState.root), focused: termState.focused ? termState.focused.id : null };
  }

  // サーバー側への保存（デバウンス）。別のPCから開いても同じターミナルに接続できるようにするため。
  let termServerSaveTimer = null;
  let termServerSavePending = null;
  function saveTermStateToServer() {
    termServerSavePending = serializeTermState();
    clearTimeout(termServerSaveTimer);
    termServerSaveTimer = setTimeout(() => {
      const s = termServerSavePending;
      termServerSavePending = null;
      if (!s) return;
      API.put("/api/term/state", { state: s }).catch(() => {});
    }, 300);
  }

  // ペイン構成（分割・cwd・id）を localStorage に保存し、リロード後に復元して再接続できるようにする
  function saveTermState() {
    try {
      localStorage.setItem(TERM_STATE_KEY, JSON.stringify(serializeTermState()));
      if (termState.focused) localStorage.setItem(TERM_FOCUS_KEY, termState.focused.id);
    } catch {}
    saveTermStateToServer();
  }

  // ペイン構成を復元する。サーバー側に保存された構成を優先し（別のPCで使っていた構成）、
  // 無ければこのブラウザの localStorage を使う。どちらも無ければ false を返す。
  async function restoreTermState() {
    let data = null;
    try {
      const d = await API.get("/api/term/state");
      if (d && d.state && typeof d.state === "object") data = d.state;
    } catch {}
    if (!data) {
      try {
        data = JSON.parse(localStorage.getItem(TERM_STATE_KEY));
      } catch {}
    }
    // サーバー形式は { root, focused }、旧 localStorage 形式はツリー直列
    const rootData = data && typeof data === "object" && data.root !== undefined ? data.root : data;
    const fid = (data && data.focused) || localStorage.getItem(TERM_FOCUS_KEY);
    if (!rootData || typeof rootData !== "object" || (rootData.k !== "p" && rootData.k !== "r" && rootData.k !== "c")) return false;
    const build = (d, parent) => {
      if (d.k === "p") {
        const pane = createPane(d.cwd || "", d.id, d.user);
        const node = paneNode(pane);
        pane.node = node;
        node.parent = parent;
        buildPaneDom(pane);
        openPaneTerminal(pane);
        return node;
      }
      const kind = d.k === "r" ? "row" : "col";
      const node = { kind, children: [], parent, el: null, divEl: null };
      const wrapEl = document.createElement("div");
      wrapEl.className = kind === "row" ? "term-split-row" : "term-split-col";
      const div = document.createElement("div");
      div.className = "term-divider";
      node.el = wrapEl;
      node.divEl = div;
      (Array.isArray(d.ch) ? d.ch : []).forEach((cd, i) => {
        const child = build(cd, node);
        node.children.push(child);
        wrapEl.append(child.el);
        if (i === 0) wrapEl.append(div);
      });
      initDivider(div, wrapEl, kind);
      return node;
    };
    const root = build(rootData, null);
    termState.root = root;
    if (root && root.el) els.terminalWorkspace.appendChild(root.el);
    if (fid && termState.panes.has(fid)) termState.focused = termState.panes.get(fid);
    return true;
  }

  async function setupTerminal() {
    const Terminal = window.Terminal;
    if (!Terminal) return;
    // 前回のペイン構成（分割・cwd・id）を復元して、サーバー側で保持しているプロセスに再接続する
    const restored = await restoreTermState();
    if (!restored) {
      const pane = createPane("");
      const node = paneNode(pane);
      termState.root = node;
      pane.node = node;
      buildPaneDom(pane);
      els.terminalWorkspace.appendChild(pane.el);
      openPaneTerminal(pane);
    }
    const focus = termState.focused || firstPaneIn(termState.root);
    if (focus) focusPane(focus);
    updateCloseButtons();
    new ResizeObserver(() => fitAll()).observe(els.terminalWorkspace);
    // 前回ターミナルを開いていたなら同じ状態で表示する
    if (localStorage.getItem(TERM_VISIBLE_KEY) === "1") showTerminalPanel();
  }

  function copySelection(term) {
    const sel = term.getSelection();
    if (sel) copyText(sel).catch(() => {});
  }

  function copyText(text) {
    const fallback = () =>
      new Promise((resolve, reject) => {
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.focus();
        ta.select();
        try {
          document.execCommand("copy") ? resolve() : reject(new Error("copy failed"));
        } catch (e) {
          reject(e);
        } finally {
          ta.remove();
        }
      });
    if (navigator.clipboard && navigator.clipboard.writeText) {
      return navigator.clipboard.writeText(text).catch(fallback);
    }
    return fallback();
  }

  function fitPane(pane) {
    if (!pane || !pane.fit || !pane.term) return;
    try { pane.fit.fit(); } catch {}
  }

  function fitAll() {
    for (const p of termState.panes.values()) fitPane(p);
  }

  function showTerminalPanel() {
    els.terminal.classList.remove("hidden");
    $("btn-terminal").classList.add("active");
    $("divider-terminal").classList.remove("hidden");
    localStorage.setItem(TERM_VISIBLE_KEY, "1");
    setTimeout(() => {
      fitAll();
      const p = activePane();
      if (p && p.term) { try { p.term.focus(); } catch {} }
      revealPane(p);
    }, 30);
  }

  function hideTerminalPanel() {
    els.terminal.classList.add("hidden");
    $("btn-terminal").classList.remove("active");
    $("divider-terminal").classList.add("hidden");
    localStorage.setItem(TERM_VISIBLE_KEY, "0");
  }

  function toggleTerminal() {
    if (els.terminal.classList.contains("hidden")) showTerminalPanel();
    else hideTerminalPanel();
  }

  function updateFreebuffBtn() {
    const p = activePane();
    const cmd = p ? p.runningCmd || "" : "";
    $("btn-freebuff").classList.toggle("active", cmd === "freebuff");
    $("btn-cline").classList.toggle("active", cmd === "cline");
    $("btn-opencode").classList.toggle("active", cmd === "opencode");
    $("btn-kilo").classList.toggle("active", cmd === "kilo");
    $("btn-ag").classList.toggle("active", cmd === "agy");
    $("btn-copilot").classList.toggle("active", cmd === "copilot");
  }

  // 「freebuff」/「cline」/「opencode」/「agy」/「copilot」起動処理（ツールバーおよび右クリックメニュー共通）
  // ターミナルウィンドウが開いているときは分割して新しいペインで起動する。
  // 閉じているときは分割せず、最初のサブウィンドウで起動する。
  // relPath が指定された場合は作業ディレクトリ(cwd)を設定する。
  // AI設定パネルの「自動承認」/「スタンドアロン」が ON のツールは対応するオプションを付けて起動する。
  const AI_SETTINGS_OC_AUTO_KEY = "selfcode.ocAutoApprove";
  const AI_SETTINGS_OC_STANDALONE_KEY = "selfcode.ocStandalone";
  const AI_SETTINGS_KILO_AUTO_KEY = "selfcode.kiloAutoApprove";
  const AI_SETTINGS_FREEBUFF_AUTO_KEY = "selfcode.freebuffAutoApprove";
  const AI_SETTINGS_AGY_AUTO_KEY = "selfcode.agyAutoApprove";
  const AI_SETTINGS_COPILOT_AUTO_KEY = "selfcode.copilotAutoApprove";

  function toolLaunchArgs(cmd) {
    const args = [];
    if (cmd === "opencode") {
      if ($("ais-oc-auto") && $("ais-oc-auto").checked) args.push("--auto");
      if ($("ais-oc-standalone") && $("ais-oc-standalone").checked) args.push("--standalone");
    } else if (cmd === "kilo" && $("ais-kilo-auto") && $("ais-kilo-auto").checked) {
      args.push("--auto");
    } else if (cmd === "freebuff" && $("ais-freebuff-auto") && $("ais-freebuff-auto").checked) {
      args.push("--trust-agents");
    } else if (cmd === "agy" && $("ais-agy-auto") && $("ais-agy-auto").checked) {
      args.push("--dangerously-skip-permissions");
    } else if (cmd === "copilot" && $("ais-copilot-auto") && $("ais-copilot-auto").checked) {
      args.push("--allow-all");
    }
    return args.length ? args : undefined;
  }

  function openToolInTerminal(cmd, relPath) {
    const wasHidden = els.terminal.classList.contains("hidden");
    showTerminalPanel();
    const pane = activePane();
    if (!pane) return;
    if (wasHidden) {
      const first = firstPaneIn(termState.root);
      if (!first) return;
      if (relPath !== undefined) setPaneCwd(first, relPath);
      if (!first.running) execPane(first, cmd, toolLaunchArgs(cmd));
      focusPane(first);
      return;
    }
    splitPane(pane); // 分割後は新しいペインがフォーカスされる
    const np = activePane();
    if (np) {
      if (relPath !== undefined) setPaneCwd(np, relPath);
      if (!np.running) execPane(np, cmd, toolLaunchArgs(cmd));
    }
  }

  function openFreebuffTerminal() {
    openToolInTerminal("freebuff");
  }

  function openClineTerminal() {
    openToolInTerminal("cline");
  }

  function openOpencodeTerminal() {
    openToolInTerminal("opencode");
  }

  function openKiloTerminal() {
    openToolInTerminal("kilo");
  }

  function openAgTerminal() {
    openToolInTerminal("agy");
  }

  function openCopilotTerminal() {
    openToolInTerminal("copilot");
  }

  // ---- AI設定パネルの opencode カード「更新」ボタン ----
  // selfcode アップデートとは別に、opencode CLI だけを最新に更新する（opencode upgrade）。
  // コンテナ選択中はコンテナ内の opencode を更新する（サーバー側で対象を切り替える）。
  let opencodeUpdateRunning = false;

  async function updateOpencode() {
    const btn = $("btn-oc-update");
    const status = $("ais-oc-update-status");
    if (!btn || opencodeUpdateRunning) return;
    opencodeUpdateRunning = true;
    const label = btn.textContent;
    btn.disabled = true;
    btn.textContent = "更新中…";
    if (status) status.textContent = "opencode を更新しています…（数分かかることがあります）";
    try {
      const r = await API.opencode.upgrade();
      const version = r && r.version ? `（${r.version}）` : "";
      if (status) status.textContent = `opencode を更新しました${version}`;
      toast("opencode を最新版に更新しました" + version);
      if (r && r.output) renderAiLog("[opencode upgrade]\n" + String(r.output).trim());
    } catch (e) {
      if (status) status.textContent = "更新に失敗しました: " + e.message;
      toast("opencode の更新に失敗しました: " + e.message, true);
    } finally {
      opencodeUpdateRunning = false;
      btn.disabled = false;
      btn.textContent = label;
    }
  }

  function toggleRootMode() {
    rootMode = !rootMode;
    $("btn-root").classList.toggle("active", rootMode);
    toast(rootMode ? "Root モード ON: opencode/cline/freebuff/kilo/agy/copilot が root で実行されます" : "Root モード OFF");
  }

  let sshTempOn = false; // 「一時SSH」ボタンの状態（/api/ssh-temp と同期）
  let updateRunning = false; // アップデート実行中フラグ（二重実行を防ぐ）

  // AI設定パネル（ツールバーの AI設定 ボタンで開閉。各 AI 関連設定はこのパネル内に置く）
  const AI_SETTINGS_KEY = "selfcode.aiSettingsVisible";

  function aiSettingsVisible() {
    return !$("aisettings").classList.contains("hidden");
  }

  function showAiSettings() {
    $("aisettings").classList.remove("hidden");
    $("divider-aisettings").classList.remove("hidden");
    $("btn-aisettings").classList.add("active");
    try { localStorage.setItem(AI_SETTINGS_KEY, "1"); } catch {}
  }

  function hideAiSettings() {
    $("aisettings").classList.add("hidden");
    $("divider-aisettings").classList.add("hidden");
    $("btn-aisettings").classList.remove("active");
    try { localStorage.setItem(AI_SETTINGS_KEY, "0"); } catch {}
  }

  function toggleAiSettings() {
    if (aiSettingsVisible()) hideAiSettings();
    else showAiSettings();
  }

  // ---- beacon.sh（共通記憶層）カード（AI設定パネル） ----
  // 状態表示 / 再起動（beacon-collector）/ 記憶フォルダを開く / オンデマンドインストール
  let beaconStatusCache = null; // 直近の /api/beacon/status の応答
  let beaconPollTimer = null; // インストール実行中の進捗ポーリング

  function beaconButtons() {
    return {
      refresh: $("btn-beacon-refresh"),
      restart: $("btn-beacon-restart"),
      stop: $("btn-beacon-stop"),
      folder: $("btn-beacon-folder"),
      install: $("btn-beacon-install"),
      reinstall: $("btn-beacon-reinstall"),
      status: $("ais-beacon-status"),
      log: $("ais-beacon-log"),
    };
  }

  async function loadBeaconStatus(showToast) {
    const btns = beaconButtons();
    if (!btns.status) return null;
    const prev = beaconStatusCache;
    try {
      const st = await API.get("/api/beacon/status", undefined, 20000);
      beaconStatusCache = st;
      renderBeaconStatus(st);
      // 「状態更新」ボタンからの再取得では、結果をトーストでフィードバックする
      if (showToast) toast("beacon.sh の状態を更新しました");
      beaconNotifyChanges(prev, st);
      return st;
    } catch (e) {
      btns.status.textContent = "beacon.sh の状態を取得できませんでした: " + e.message;
      if (showToast) toast(e.message, true);
      return null;
    }
  }

  // 直近の状態からの変化をトーストで通知する（ポーリング中のインストール完了なども拾う）
  function beaconNotifyChanges(prev, st) {
    if (!prev) return;
    if (prev.install && prev.install.running && st.install && !st.install.running) {
      if (st.install.ok) toast("beacon.sh のインストールが完了しました");
      else toast("beacon.sh のインストールに失敗しました。ログを確認してください", true);
      return;
    }
    if (!prev.installed && st.installed) toast("beacon CLI が導入されました");
  }

  function beaconStatusSummary(st) {
    try {
      if (st.install && st.install.running) return "インストール中…";
      if (st.installed) {
        // コンテナ選択中（target あり）は systemd 無し環境が多くても「停止中」と表示する
        // （ホストで稼働していてもコンテナ内で動いていなければ意味が無いため）
        const svc = st.service && st.service.available
          ? (st.service.active ? `サービス: 稼働中 (${st.service.state})` : `サービス: 停止中 (${st.service.state || "unknown"})`)
          : (st.target ? "サービス: 停止中（systemd 無し）" : "サービス: 状態不明");
        return `${st.version || "version 取得できず"} / ${svc}`;
      }
      return "未インストール";
    } catch {
      return "";
    }
  }

  function renderBeaconStatus(st) {
    const btns = beaconButtons();
    try {
      if (st.install && st.install.running) {
        btns.status.textContent = "インストール中…";
      } else if (st.installed) {
        let svcLine;
        if (!st.service || !st.service.available) {
          // コンテナ選択中は systemd 無くても意味が通るように「停止中」とする
          svcLine = st.target ? "サービス: 停止中（systemd 無し）" : "サービス: systemd 状態を取得できません";
        } else if (st.service.active) {
          svcLine = `サービス: 稼働中 (${st.service.state})`;
        } else {
          svcLine = `サービス: 停止中 (${st.service.state || "unknown"})`;
        }
        const dirLine = `記憶データ: ${st.dataDir.path}${st.dataDir.exists ? "" : "（未作成）"}`;
        const targetLine = st.target ? ` / 対象: コンテナ「${st.target.name}」` : "";
        btns.status.textContent = `${st.version || "version 取得できず"} / ${svcLine}${targetLine} / ${dirLine}`;
      } else if (st.target) {
        // コンテナ選択中で未インストール: ホスト側の導入状況は無関係にボタンを押せる
        btns.status.textContent = `コンテナ「${st.target.name}」には未インストール（「インストール」でコンテナ内に CLI とエンドポイントを導入できます）`;
      } else {
        btns.status.textContent = "未インストール（「インストール」で CLI とエンドポイントを導入できます）";
      }
    } catch {}
    try {
      // インストールの進捗・完了ログの表示（実行中は 2 秒間隔でポーリング）
      if (btns.log) {
        const lines = String((st.install && st.install.log) || "").split("\n").filter(Boolean);
        if (lines.length) {
          btns.log.hidden = false;
          btns.log.textContent = lines.slice(-40).join("\n");
          btns.log.scrollTop = btns.log.scrollHeight;
        } else {
          btns.log.hidden = true;
          btns.log.textContent = "";
        }
      }
      clearInterval(beaconPollTimer);
      beaconPollTimer = null;
      if (st.install && st.install.running && aiSettingsVisible()) {
        beaconPollTimer = setInterval(loadBeaconStatus, 2000);
      }
    } catch {}
    try {
      const running = !!(st.install && st.install.running);
      // 「インストール」は導入済み・実行中のどちらでも無効化しておく（完了まで押させない）
      if (btns.install) {
        btns.install.disabled = !!st.installed || running;
      }
      // 「再インストール」は未導入時は通常インストールと同じ動作になるため押せても良い。
      // 実行中だけ無効化する。
      if (btns.reinstall) {
        btns.reinstall.disabled = running;
      }
      if (btns.restart) btns.restart.disabled = !st.installed;
      if (btns.stop) btns.stop.disabled = !st.installed;
    } catch {}
  }

  async function installBeacon() {
    const st = beaconStatusCache;
    const inContainer = !!(st && st.target);
    const targetLine = inContainer ? `コンテナ「${st.target.name}」内に ` : "";
    if (!confirm(
      `${targetLine}beacon.sh (Agent Beacon) をインストールしますか？\n\n` +
      "・公式リリースから CLI を導入\n" +
      "・opencode / claude / codex などのセッション記録をローカル (BEACON_DATA_DIR) に収集するようエンドポイントを設定\n" +
      (inContainer ? "・コンテナ内は systemd が無いことが多く、サービス（beacon-collector）は構成されません\n" : "") +
      "\n完了するとこのカードの状態とログに反映されます。"
    )) return;
    await runBeaconInstall();
  }

  // 「再インストール」: 導入済み環境でも CLI 導入をスキップし、
  // エンドポイント（--log-path による書き込み先設定）をやり直して収集を再開する。
  // 既存環境で selfcode を更新した際に、旧書き込み先から BEACON_DATA_DIR への移行に使える。
  async function reinstallBeacon() {
    const st = beaconStatusCache;
    const inContainer = !!(st && st.target);
    const targetLine = inContainer ? `コンテナ「${st.target.name}」内で ` : "";
    if (!confirm(
      `${targetLine}beacon.sh (Agent Beacon) を再インストールしますか？\n\n` +
      "・導入済みなら CLI の再導入はスキップ（無ければ導入）\n" +
      "・エンドポイントを現在の BEACON_DATA_DIR で再設定し、セッション記録の収集を再開\n" +
      "\n「停止」で止めていた収集もこのボタンで再開できます。"
    )) return;
    await runBeaconInstall();
  }

  async function runBeaconInstall() {
    try {
      await API.post("/api/beacon/install", {}, undefined, 8000);
      toast("beacon.sh のインストールを開始しました");
      const btns = beaconButtons();
      if (btns.log) btns.log.hidden = false;
      if (btns.status) btns.status.textContent = "インストール中…";
      await loadBeaconStatus();
    } catch (e) {
      toast(e.message, true);
      loadBeaconStatus();
    }
  }

  // 「停止」: beacon-collector を停止・無効化してセッション記録の収集をやめる。
  // 再開は「再起動」または「再インストール」。
  async function stopBeacon() {
    const st = beaconStatusCache;
    if (!confirm(
      "beacon-collector サービスを停止・無効化しますか？\n\n" +
      "・AI セッションの記録収集が止まります（CLI 自体は残ります）\n" +
      "・再開は「再起動」または「再インストール」"
    )) return;
    const btns = beaconButtons();
    if (btns.stop) btns.stop.disabled = true;
    try {
      await API.post("/api/beacon/stop", {}, undefined, 70000);
      toast("beacon-collector を停止しました");
    } catch (e) {
      toast(e.message, true);
    }
    if (btns.stop) btns.stop.disabled = false;
    loadBeaconStatus();
  }

  async function restartBeacon() {
    if (!confirm("beacon-collector サービスを再起動しますか？")) return;
    const btns = beaconButtons();
    if (btns.restart) btns.restart.disabled = true;
    try {
      await API.post("/api/beacon/restart", {}, undefined, 70000);
      toast("beacon-collector を再起動しました");
    } catch (e) {
      toast(e.message, true);
    }
    if (btns.restart) btns.restart.disabled = false;
    loadBeaconStatus();
  }

  // BEACON_DATA_DIR をエクスプローラで開く（エクスプローラが閉じていたら開いてから展開）
  function openBeaconFolder() {
    const st = beaconStatusCache;
    const dir = st && st.dataDir ? st.dataDir.path : "";
    if (!dir) {
      toast("beacon.sh の状態を先に取得してください", true);
      loadBeaconStatus();
      return;
    }
    const rel = relPath(dir).replace(/^\/+/, "");
    if (els.sidebar.classList.contains("hidden")) $("btn-explorer").click();
    revealInExplorer(rel);
  }

  // ---- ヘッドレスブラウザカード（AI設定パネル） ----
  // Chromium / Xvfb / CDP 起動スクリプトを導入する（Hermes CLI 自体は導入しない）
  let headlessBrowserStatusCache = null;
  let headlessBrowserPollTimer = null;

  function headlessBrowserButtons() {
    return {
      install: $("btn-headless-browser-install"),
      refresh: $("btn-headless-browser-refresh"),
      font: $("btn-headless-browser-font"),
      status: $("ais-headless-browser-status"),
      log: $("ais-log"),
      logEmpty: $("ais-log-empty"),
    };
  }

  // AI設定パネル最下部の「ログ」カードを描画する（ヘッドレスブラウザ／日本語フォントのインストールログ）
  function renderAiLog(text) {
    const btns = headlessBrowserButtons();
    const log = text || "";
    if (btns.log) {
      btns.log.hidden = !log;
      btns.log.textContent = log;
      btns.log.scrollTop = btns.log.scrollHeight;
    }
    if (btns.logEmpty) btns.logEmpty.hidden = !!log;
  }

  async function loadHeadlessBrowserStatus(showToast) {
    const btns = headlessBrowserButtons();
    if (!btns.status) return null;
    try {
      const st = await API.get("/api/headless-browser/status", undefined, 20000);
      headlessBrowserStatusCache = st;
      renderHeadlessBrowserStatus(st);
      if (showToast) toast("ヘッドレスブラウザの状態を更新しました");
      return st;
    } catch (e) {
      btns.status.textContent = "状態を取得できませんでした: " + e.message;
      if (showToast) toast(e.message, true);
      return null;
    }
  }

  function renderHeadlessBrowserStatus(st) {
    const btns = headlessBrowserButtons();
    if (!btns.status) return;
    const bits = [];
    if (st.target) bits.push(`対象: コンテナ「${st.target.name}」`);
    else bits.push("対象: ホスト");
    if (st.installed) {
      bits.push(`インストール済み${st.version ? ` (${st.version})` : ""}`);
      if (st.binPath) bits.push(`ブラウザ: ${st.binPath}`);
      bits.push(`Xvfb: ${st.xvfb ? "あり" : "なし"}`);
    } else {
      bits.push("未インストール（「インストール」で Chromium / Xvfb を導入できます）");
    }
    const cdp = st.cdp || {};
    bits.push(cdp.running ? `CDP: 稼働中 (${cdp.cdpUrl || "http://localhost:9222"})` : "CDP: 停止中");
    if (st.install && st.install.running) bits.push("インストール: 実行中…");
    else if (st.install && st.install.ok === true) bits.push("インストール: 完了");
    else if (st.install && st.install.ok === false) bits.push("インストール: 失敗");
    const font = st.japaneseFont || {};
    const fontInstall = font.install || {};
    bits.push(font.installed ? "日本語フォント: インストール済み" : "日本語フォント: 未インストール");
    if (fontInstall.running) bits.push("日本語フォント: インストール中…");
    else if (fontInstall.ok === true) bits.push("日本語フォント: インストール完了");
    else if (fontInstall.ok === false) bits.push("日本語フォント: インストール失敗");
    btns.status.textContent = bits.join("\n");

    const logs = [(st.install && st.install.log) || "", fontInstall.log || ""].filter(Boolean);
    renderAiLog(logs.join("\n"));
    // 実行中だけ無効化（ブラウザが導入済みでもスクリプトの再配置に使えるようにする）
    if (btns.install) btns.install.disabled = !!(st.install && st.install.running);
    if (btns.font) btns.font.disabled = !!fontInstall.running;
    clearInterval(headlessBrowserPollTimer);
    headlessBrowserPollTimer = null;
    if (((st.install && st.install.running) || fontInstall.running) && aiSettingsVisible()) {
      headlessBrowserPollTimer = setInterval(loadHeadlessBrowserStatus, 2000);
    }
  }

  async function installHeadlessBrowser() {
    const st = headlessBrowserStatusCache;
    const inContainer = !!(st && st.target);
    if (!confirm(
      `${inContainer ? `コンテナ「${st.target.name}」内に ` : ""}ヘッドレスブラウザ環境をインストールしますか？\n\n` +
      "・Chromium 系ブラウザ / Xvfb / 依存ライブラリを導入\n" +
      "・~/.hermes/ に CDP ブラウザの起動・停止スクリプトを配置\n" +
      "・Hermes CLI 自体はインストールしません\n" +
      "\n完了すると状態はこのカード、進捗は「ログ」カードに反映されます。"
    )) return;
    try {
      await API.post("/api/headless-browser/install", {}, undefined, 8000);
      toast("ヘッドレスブラウザのインストールを開始しました");
      renderAiLog("");
      const btns = headlessBrowserButtons();
      if (btns.status) btns.status.textContent = "インストール中…";
      await loadHeadlessBrowserStatus();
    } catch (e) {
      toast(e.message, true);
      loadHeadlessBrowserStatus();
    }
  }

  async function installJapaneseFont() {
    const st = headlessBrowserStatusCache;
    const inContainer = !!(st && st.target);
    if (!confirm(
      `${inContainer ? `コンテナ「${st.target.name}」内に ` : ""}日本語フォント (fonts-noto-cjk) をインストールしますか？\n\n` +
      "・ヘッドレスブラウザで日本語を表示できるようにします\n" +
      "\n完了すると状態はこのカード、進捗は「ログ」カードに反映されます。"
    )) return;
    try {
      await API.post("/api/headless-browser/font", {}, undefined, 8000);
      toast("日本語フォントのインストールを開始しました");
      renderAiLog("");
      const btns = headlessBrowserButtons();
      if (btns.status) btns.status.textContent = "日本語フォントをインストール中…";
      await loadHeadlessBrowserStatus();
    } catch (e) {
      toast(e.message, true);
      loadHeadlessBrowserStatus();
    }
  }

  // 「ログ」カードのクリア: サーバー側のログバッファも消す（ポーリングで復活しないように）
  async function clearAiLog() {
    try {
      await API.post("/api/headless-browser/log/clear", {}, undefined, 8000);
      renderAiLog("");
      const st = headlessBrowserStatusCache;
      if (st) {
        if (st.install) st.install.log = "";
        if (st.japaneseFont && st.japaneseFont.install) st.japaneseFont.install.log = "";
      }
      toast("ログをクリアしました");
    } catch (e) {
      toast(e.message, true);
    }
  }

  // 「一時SSH」ボタン: agy などの OAuth 認証を手元 PC から行えるよう、
  // 選択中のコンテナ（未選択ならホスト）の SSH パスワード認証を一時的に有効化する
  async function toggleSshTemp() {
    const next = !sshTempOn;
    if (next) {
      const isContainer = !!containerInfo;
      const targetLabel = isContainer ? `コンテナ「${containerInfo.name}」` : "ホスト";
      let confirmMsg = "";
      if (isContainer) {
        confirmMsg =
          "「一時SSH」を ON にします。\n\n" +
          `対象: ${targetLabel}\n` +
          "・root パスワードを「selfcode」に設定\n" +
          "・SSH のパスワード認証・root ログインを一時的に有効化\n" +
          "・sshd を再起動\n\n" +
          "認証が完了したら、もう一度このボタンを押して OFF にしてください。\n" +
          "続行しますか？";
      } else {
        const userDesc = termUser && termUser !== "root" ? `ユーザー「${termUser}」` : "現在のユーザー";
        confirmMsg =
          "「一時SSH」を ON にします。\n\n" +
          `対象: ${targetLabel}\n` +
          "・SSH のパスワード認証を一時的に有効化\n" +
          "・キーリング（D-Bus / Secret Service）連携を有効化\n" +
          "・sshd を再起動\n\n" +
          `※ パスワードは変更しません。${userDesc}の既存パスワードで SSH 接続してください。\n\n` +
          "認証が完了したら、もう一度このボタンを押して OFF にしてください。\n" +
          "続行しますか？";
      }
      const ok = confirm(confirmMsg);
      if (!ok) return;
    }
    try {
      const result = await postSshTemp(next);
      // openssh-server が未導入の場合は確認してからインストール付きで再実行する
      if (result === "need-install") {
        const ok = confirm(
          "openssh-server がインストールされていません。\n" +
            "インストールしてから一時SSHを有効化しますか？（数分かかることがあります）"
        );
        if (!ok) {
          toast("一時SSHは有効化しませんでした");
          return;
        }
        await postSshTemp(next, true);
      }
    } catch (e) {
      toast(e.message, true);
    }
  }

  // /api/ssh-temp に POST し、結果をボタンとターミナルに反映する
  async function postSshTemp(on, installSshd) {
    const r = await fetch("/api/ssh-temp", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ on, installSshd: !!installSshd }),
    });
    const j = await r.json().catch(() => ({}));
    if (j.needSshdInstall) return "need-install";
    if (!r.ok) throw new Error(j.error || "一時SSHの切り替えに失敗しました");
    sshTempOn = !!j.on;
    $("btn-ssh-temp").classList.toggle("active", sshTempOn);
    if (j.guide) writeTermMessage(j.guide);
    else toast(sshTempOn ? "一時SSHを ON にしました" : "一時SSHを OFF にしました（設定を復元）");
    return "ok";
  }

  // ターミナルに案内メッセージを表示する（一時SSH の使い方など）
  function writeTermMessage(text) {
    showTerminalPanel();
    const pane = activePane();
    if (!pane) return;
    pane.term.write("\r\n\x1b[90m" + String(text).replace(/\r\n/g, "\n").replace(/\n/g, "\r\n") + "\x1b[0m\r\n");
    fitPane(pane);
  }

  // ターミナルで指定フォルダを開く（右クリックメニューおよび GitHub パネル用）
  // ターミナルが既に開いている場合は分割して新しいペインで開き、閉じている場合は最初のペインを使う。
  function openTerminalAt(relPath) {
    const p = relPath || "";
    const wasHidden = els.terminal.classList.contains("hidden");
    showTerminalPanel();
    const pane = activePane();
    if (!pane) return;
    if (wasHidden) {
      const first = firstPaneIn(termState.root);
      if (first) {
        setPaneCwd(first, p);
        focusPane(first);
      }
      return;
    }
    splitPane(pane); // 分割後は新しいペインがフォーカスされる
    const np = activePane();
    if (np) setPaneCwd(np, p);
  }

  // GitHub パネルの Term ボタン用: ターミナルで開き、エクスプローラもそのフォルダへ移動する。
  function openFolderAt(relPath) {
    const p = relPath || "";
    openTerminalAt(p);
    revealInExplorer(p);
  }

  // エクスプローラを指定フォルダまで展開して選択・スクロールする（GitHub パネルの Term ボタン用）
  function revealInExplorer(relPath) {
    const path = String(relPath || "").replace(/^\/+/, "");
    // ルートからターゲットまでの全フォルダ（ターゲット自身も含む）を展開対象にする
    const parts = path.split("/").filter(Boolean);
    let cur = "";
    for (const part of parts) {
      cur = cur ? cur + "/" + part : part;
      expandedDirs.add(cur);
    }
    saveTreeState();
    refreshTree();
    // populate は非同期（階層が深いと複数ラウンド）なので、ノードが現れるまで待ってから選択・スクロールする
    const selectWhenReady = () => {
      let target = null;
      for (const n of els.tree.querySelectorAll(".tree-node")) {
        if (n.dataset.path === path) {
          target = n;
          break;
        }
      }
      if (!target) return false;
      for (const n of els.tree.querySelectorAll(".tree-node")) n.classList.remove("selected");
      target.classList.add("selected");
      try { target.scrollIntoView({ block: "nearest" }); } catch {}
      return true;
    };
    let tries = 0;
    const iv = setInterval(() => {
      if (selectWhenReady() || ++tries > 40) clearInterval(iv);
    }, 100);
  }

  // 指定フォルダを cwd として CLI ツール（opencode / cline / freebuff / agy / copilot）を起動する（右クリックメニュー用）
  function openToolAt(cmd, relPath) {
    openToolInTerminal(cmd, relPath);
  }

  function openFreebuffAt(relPath) {
    openToolAt("freebuff", relPath);
  }

  function openClineAt(relPath) {
    openToolAt("cline", relPath);
  }

  function openOpencodeAt(relPath) {
    openToolAt("opencode", relPath);
  }

  function openAgyAt(relPath) {
    openToolAt("agy", relPath);
  }

  function openCopilotAt(relPath) {
    openToolAt("copilot", relPath);
  }

  function openKiloAt(relPath) {
    openToolAt("kilo", relPath);
  }

  // ---- 通知表示（AI設定パネルの「通知表示」チェックボックス） ----
  // ON のとき、AI ツール実行中に質問・承認確認など入力待ちが発生した場合や、
  // 実行が完了（プロセス終了）した場合にブラウザの通知機能で知らせる。
  const NOTIFY_IDLE_KEY = "selfcode.notifyOnIdle";
  // 出力がこの時間止まったら入力待ちとみなす
  const NOTIFY_IDLE_MS = 5000;
  // 終了（タスク完了）通知の対象 CLI
  const NOTIFY_AI_CMDS = new Set(["freebuff", "cline", "opencode", "agy", "kilo", "copilot"]);
  // 入力待ちっぽい出力かのざっくり判定
  const NOTIFY_WAIT_RE = /\[y\/n\]|\(y\/n\)|\[Y\/n\]|\(yes\/no\)|yes\/no|press (enter|any key)|press \[|choose (one|an option)|select (one|an option)|continue\?|proceed\?|are you sure|do you want|shall I|may I|waiting for|awaiting|needs your|require(s)? (your )?(input|approval|permission|confirmation)|permission|approval|confirm|login|sign[\s_\-]*in|承認|許可|確認が必要|続行しますか|実行しますか|よろしいですか|入力してください|選択してください|答えてください|教えてください|\?\s*$|？\s*$/i;

  function notifyEnabled() {
    const el = $("ais-notify");
    return !!el && el.checked;
  }

  // ANSI エスケープを除去する。SGR（色・属性）はそのまま消し、カーソル移動・
  // 画面消去系の CSI は改行へ置換する。フルスクリーン TUI（opencode 等）の再描画で
  // 行区切りが失われても、描画上の行を復元できるようにするため。
  function stripAnsi(s) {
    return String(s || "")
      .replace(/\x1b\][^\x07]*\x07/g, "")
      .replace(/\x1b\][^\x1b]*\x1b\\/g, "")
      .replace(/\x1b\[[0-?]*m/g, "")
      .replace(/\x1b\[[0-?]*[a-zA-Z]/g, "\n")
      .replace(/\x1b[()][0-9A-Z]/g, "")
      .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f]/g, "");
  }

  // 通知を送る（ページ内トースト + ブラウザ通知 + タブタイトル点滅 + 着信音）。
  // 通知自体はブラウザ（PC側）で処理される。タブを開いていない・他のタブを見ている
  // 状態でも知らせられるよう、Service Worker 経由の showNotification（クリックで
  // selfcode のタブを前面化）を使い、合わせてタイトル点滅と着信音でも知らせる。
  let notifySWReady = null;
  let notifyAudioCtx = null;

  function initNotifySW() {
    try {
      if (!navigator.serviceWorker || !window.isSecureContext) return;
      notifySWReady = navigator.serviceWorker
        .register("/sw.js", { scope: "/" })
        .catch(() => { notifySWReady = null; return null; });
    } catch {}
  }

  let titleFlashTimer = null;
  let baseTitle = null;

  // バックグラウンド中はタブタイトルを点滅させて気付けるようにする
  function flashTitle(label) {
    if (!document.hidden) return;
    if (baseTitle === null) baseTitle = document.title || "selfcode";
    if (titleFlashTimer) clearInterval(titleFlashTimer);
    let on = false;
    titleFlashTimer = setInterval(() => {
      on = !on;
      document.title = on ? `(呼) ${label}` : baseTitle;
    }, 1000);
  }

  function stopFlashTitle() {
    if (titleFlashTimer) { clearInterval(titleFlashTimer); titleFlashTimer = null; }
    if (baseTitle !== null && document.title !== baseTitle) document.title = baseTitle;
  }

  // 着信音（AudioContext はユーザー操作で解錠してあるときだけ鳴る。鳴らなくても通知自体は送る）
  function notifyBeep() {
    try {
      if (!notifyAudioCtx || notifyAudioCtx.state !== "running") return;
      const ctx = notifyAudioCtx;
      const t0 = ctx.currentTime;
      [880, 1174.66].forEach((f, i) => {
        const o = ctx.createOscillator();
        const g = ctx.createGain();
        o.connect(g); g.connect(ctx.destination);
        o.type = "sine"; o.frequency.value = f;
        const t = t0 + i * 0.18;
        g.gain.setValueAtTime(0.0001, t);
        g.gain.exponentialRampToValueAtTime(0.12, t + 0.02);
        g.gain.exponentialRampToValueAtTime(0.0001, t + 0.16);
        o.start(t); o.stop(t + 0.18);
      });
    } catch {}
  }

  function unlockNotifyAudio() {
    try {
      if (!notifyAudioCtx) {
        const AC = window.AudioContext || window.webkitAudioContext;
        if (!AC) return;
        notifyAudioCtx = new AC();
      }
      if (notifyAudioCtx.state === "suspended") notifyAudioCtx.resume().catch(() => {});
    } catch {}
  }

  // OS レベルの通知（Service Worker 経由が最佳。不可なら通常の Notification、
  // それも無ければスキップ — トースト・タイトル点滅・着信音は常に送られる）
  function showOsNotification(title, body) {
    const opts = { body: String(body || "").slice(0, 300) };
    const send = async () => {
      try {
        if ("Notification" in window && Notification.permission === "granted") {
          if (notifySWReady && navigator.serviceWorker) {
            const reg = await notifySWReady;
            if (reg) { await reg.showNotification(title, opts); return; }
          }
          const n = new Notification(title, opts);
          n.onclick = () => { try { window.focus(); n.close(); } catch {} };
        }
      } catch (e) {
        try { console.warn("OS通知の送信に失敗しました", e); } catch {}
      }
    };
    send();
  }

  function browserNotify(title, body) {
    const text = String(body || "").replace(/\s+/g, " ").trim();
    const label = text ? `${title} — ${text.slice(-120)}` : title;
    toast(label);
    flashTitle(label);
    notifyBeep();
    showOsNotification(title, text);
  }

  // AI設定パネルの「通知表示」欄に、OS通知が使える状態かどうかを表示する
  function refreshNotifyStatus() {
    const el = $("ais-notify-status");
    if (!el) return;
    if (!window.isSecureContext || !("Notification" in window)) {
      el.textContent = "この環境ではOS通知を使えません（HTTPS または localhost で開いてください）。タイトル点滅・着信音・ページ内トーストで通知します。";
      return;
    }
    if (Notification.permission === "granted") {
      el.textContent = "ブラウザ通知: 許可済み（OS通知が届きます）";
    } else if (Notification.permission === "denied") {
      el.textContent = "ブラウザ通知: 拒否されています（ブラウザのサイト設定から許可してください）";
    } else {
      el.textContent = "ブラウザ通知: 未設定（チェックを入れ直すと許可を求めます）";
    }
  }

  // 定期チェック: 実行中のコマンドの出力が止まっており、出力末尾が
  // 入力待ち（質問・確認・承認など）っぽければブラウザ通知する。
  // 通知したら新しい出力が来るまで再通知しない。
  function notifyIdleTick() {
    if (!notifyEnabled()) return;
    const now = Date.now();
    for (const p of termState.panes.values()) {
      if (p.closed || !p.running || p.waitNotified || !p.lastDataAt) continue;
      if (now - p.lastDataAt < NOTIFY_IDLE_MS) continue;
      const tail = (p.plainLog || "").slice(-8000).replace(/\r/g, "");
      const lines = tail.split("\n");
      let hit = "";
      for (let i = lines.length - 1; i >= 0; i--) {
        const t = lines[i].trim();
        if (t && NOTIFY_WAIT_RE.test(t)) { hit = t; break; }
      }
      if (!hit) continue;
      p.waitNotified = true;
      const label = p.runningCmd ? `${p.runningCmd} が入力待ちのようです` : "ターミナルが入力待ちのようです";
      browserNotify(label, hit.slice(-200));
    }
  }

  // プロセス終了（タスク完了）通知
  function notifyPaneExit(pane, cmd, code) {
    if (pane && pane.waitNotified) pane.waitNotified = false;
    if (!notifyEnabled() || !NOTIFY_AI_CMDS.has(cmd)) return;
    const name = cmd === "agy" ? "agy (Antigravity CLI)" : cmd === "copilot" ? "GitHub Copilot CLI" : cmd;
    browserNotify(`${name} が終了しました`, code === 0 ? "タスク完了（終了コード 0）" : `終了コード: ${code}`);
  }

  function paneLogTail(id, n) {
    const p = termState.panes.get(id);
    if (!p || p.closed) return "";
    const log = p.log || "";
    const max = Number(n) > 0 ? Number(n) : 8000;
    return log.slice(-max);
  }

  function sendInputToPane(id, text) {
    const p = termState.panes.get(id);
    if (!p || p.closed) return false;
    sendPane(p, { type: "input", data: String(text ?? "") });
    return true;
  }

  function execInPane(id, cmd, args) {
    const p = termState.panes.get(id);
    if (!p || p.closed) return false;
    execPane(p, cmd, args);
    return true;
  }

  function clearBridgeRoles() {
    for (const p of termState.panes.values()) {
      if (p.role === "cline" || p.role === "opencode") p.role = null;
    }
    updateAllTitles();
    saveTermState();
  }

  // AI連携用に cline(PM) / opencode(実装) の2ペインを用意する。
  // 既存の役割ペインが生きていれば再利用し、無ければ分割して作成して各ツールを起動する。
  // opts.launch === false の場合はペイン確保のみ行い、起動は呼び出し側（引数付きラン）に任せる。
  function ensureBridgePanes(cwd, opts) {
    const rel = String(cwd || "").replace(/^\/+/, "");
    const launch = !opts || opts.launch !== false;
    showTerminalPanel();
    const findRole = (role) => {
      for (const p of termState.panes.values()) {
        if (!p.closed && p.role === role) return p;
      }
      return null;
    };
    const prepare = (role, cmd) => {
      let pane = findRole(role);
      if (pane) {
        if (pane.cwd !== rel) {
          pane.cwd = rel;
          setPaneTitle(pane);
        }
        focusPane(pane);
        if (launch && cmd && !pane.running) execPane(pane, cmd);
        return pane;
      }
      let base = activePane() || firstPaneIn(termState.root);
      if (!base) {
        const np = createPane(rel);
        const node = paneNode(np);
        termState.root = node;
        np.node = node;
        buildPaneDom(np);
        els.terminalWorkspace.appendChild(np.el);
        openPaneTerminal(np);
        base = np;
      }
      // 空きペイン（何も実行していない最初のペイン）があればそれを再利用し、無ければ分割する
      if (!base.running && !base.role) {
        pane = base;
      } else {
        splitPane(base); // 分割後は新しいペインがフォーカスされる
        pane = activePane() || base;
      }
      if (!pane) return null;
      pane.role = role;
      pane.cwd = rel;
      setPaneTitle(pane);
      saveTermState();
      focusPane(pane);
      if (launch && cmd && !pane.running) execPane(pane, cmd);
      return pane;
    };
    const clinePane = prepare("cline", "cline");
    // opencode 側は cline と別ペインになるよう、cline を基準に分割する
    let ocPane = findRole("opencode");
    if (ocPane && ocPane !== clinePane) {
      if (ocPane.cwd !== rel) {
        ocPane.cwd = rel;
        setPaneTitle(ocPane);
      }
      if (launch && !ocPane.running) execPane(ocPane, "opencode", toolLaunchArgs("opencode"));
    } else {
      if (ocPane === clinePane) ocPane.role = null;
      if (clinePane) {
        splitPane(clinePane);
        ocPane = activePane();
      } else {
        ocPane = null;
      }
      if (ocPane) {
        ocPane.role = "opencode";
        ocPane.cwd = rel;
        setPaneTitle(ocPane);
        saveTermState();
        if (launch && !ocPane.running) execPane(ocPane, "opencode", toolLaunchArgs("opencode"));
      }
    }
    updateCloseButtons();
    requestAnimationFrame(fitAll);
    return {
      cline: clinePane && !clinePane.closed ? clinePane.id : null,
      opencode: ocPane && !ocPane.closed ? ocPane.id : null,
    };
  }

  function clamp(v, min, max) {
    return Math.max(min, Math.min(max, v));
  }

  // 区切り線のドラッグでは、左側のパネルを広げて後続を右へ押し出す（エクスプローラと同じ動作）
  const EDITOR_W_KEY = "selfcode.editorWidth";
  const EDITOR_W_MIN = 130;
  const EDITOR_W_MAX = 3000;
  let currentEditorW = 0;
  // ターミナル見出しのハンドルで各ペインの幅を変更する
  const TERM_PANE_W_KEY = "selfcode.termPaneWidth";
  const TERM_PANE_W_MIGRATED_KEY = "selfcode.termPaneWidth.migrated600";
  const TERM_PANE_W_MIN = 320;
  const TERM_PANE_W_MAX = 2400;
  const TERM_PANE_W_DEFAULT = 600;
  let currentTermPaneW = TERM_PANE_W_DEFAULT;
  // 説明(空状態)を表示できる最小のエディタ領域の高さ
  const EMPTY_MIN_H = 200;
  function applyEditorWidth(px) {
    currentEditorW = clamp(px, EDITOR_W_MIN, EDITOR_W_MAX);
    // flex:1 0 0 のまま最小幅を指定すると、free space を超えた分だけ後続を押し出せる
    els.main.style.setProperty("--editor-w", currentEditorW + "px");
  }
  function applyTermPaneWidth(px) {
    currentTermPaneW = clamp(px, TERM_PANE_W_MIN, TERM_PANE_W_MAX);
    els.terminal.style.setProperty("--term-pane-w", currentTermPaneW + "px");
    // 個別に幅を変えたペインがあれば、全体指定に戻す
    for (const p of termState.panes.values()) {
      if (p.el) { p.el.style.width = ""; p.el.style.flex = ""; }
    }
  }

  function initResizers() {
    const layout = $("layout");
    const state = { mode: null, startX: 0, startY: 0, startW: 0, startH: 0 };


    // 保存済みのエディタ幅・ターミナルペイン幅を復元
    const savedEditor = parseFloat(localStorage.getItem(EDITOR_W_KEY));
    if (savedEditor > 0) applyEditorWidth(savedEditor);
    const savedMemoW = parseFloat(localStorage.getItem(MEMO_W_KEY));
    if (savedMemoW > 0) els.memoPanel.style.width = Math.max(280, savedMemoW) + "px";
    const saved = parseFloat(localStorage.getItem(TERM_PANE_W_KEY));
    if (!localStorage.getItem(TERM_PANE_W_MIGRATED_KEY)) {
      // 600px への移行が初回のみ、保存済みの幅をデフォルトで上書きする
      applyTermPaneWidth(TERM_PANE_W_DEFAULT);
      localStorage.setItem(TERM_PANE_W_KEY, String(TERM_PANE_W_DEFAULT));
      localStorage.setItem(TERM_PANE_W_MIGRATED_KEY, "1");
    } else if (saved > 0) {
      applyTermPaneWidth(saved);
    }

    const onMove = (e) => {
      if (!state.mode) return;
      if (state.mode === "sidebar") {
        const w = clamp(state.startW + (e.clientX - state.startX), 180, layout.clientWidth * 0.5);
        els.sidebar.style.width = w + "px";
      } else if (state.mode === "memo-panel") {
        const w = clamp(state.startW + (state.startX - e.clientX), 280, layout.clientWidth * 0.6);
        els.memoPanel.style.width = w + "px";
      } else if (state.mode === "main") {
        // 右へドラッグでエディタを広げ、ターミナル以降を右へ押し出す
        applyEditorWidth(state.startW + (e.clientX - state.startX));
      } else if (state.mode === "terminalGrip") {
        // 見出しハンドルは右へドラッグでターミナルを広げる
        applyTermPaneWidth(state.startW + (e.clientX - state.startX));
      }
    };
    const onUp = () => {
      if (state.mode === "main") {
        localStorage.setItem(EDITOR_W_KEY, String(currentEditorW));
      } else if (state.mode === "terminalGrip") {
        localStorage.setItem(TERM_PANE_W_KEY, String(currentTermPaneW));
      } else if (state.mode === "memo-panel") {
        localStorage.setItem(MEMO_W_KEY, String(Math.round(els.memoPanel.getBoundingClientRect().width)));
      }
      state.mode = null;
      document.body.classList.remove("resizing-v", "resizing-h");
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      fitAll();
    };
    const begin = (e, mode, el) => {
      state.mode = mode;
      const r = el.getBoundingClientRect();
      state.startX = e.clientX;
      state.startY = e.clientY;
      state.startW = mode === "main" ? r.width : mode === "terminalGrip" ? currentTermPaneW : r.width;
      state.startH = r.height;
      e.preventDefault();
      // すべての区切り線が縦方向（幅調整）になった
      document.body.classList.add("resizing-v");
      window.addEventListener("pointermove", onMove);
      window.addEventListener("pointerup", onUp);
    };
    // pointer イベントを使うことでマウスとタッチ（iPad など）の両方でドラッグできる
    // Hermes / AI設定 / GitHub は固定幅のためリサイザーを付けない
    $("divider-sidebar").addEventListener("pointerdown", (e) => begin(e, "sidebar", els.sidebar));
    $("divider-memo-panel").addEventListener("pointerdown", (e) => begin(e, "memo-panel", els.memoPanel));
    $("divider-terminal").addEventListener("pointerdown", (e) => begin(e, "main", els.main));
    // ターミナル見出しのハンドル: 右へドラッグでターミナル（各ペイン）を広げる
    const termGrip = els.terminal.querySelector(".term-resize-grip");
    if (termGrip) termGrip.addEventListener("pointerdown", (e) => begin(e, "terminalGrip", els.terminal));
  }


  // メモパネルはメモが表示されているときだけ出す
  function syncMemoPanel() {
    const shown = !els.memo.classList.contains("hidden");
    els.memoPanel.classList.toggle("hidden", !shown);
    $("divider-memo-panel").classList.toggle("hidden", !shown);
  }

  // ---- エクスプローラ / エディタの表示切替（ツールバー左端のボタン） ----
  function toggleExplorer() {
    const show = els.sidebar.classList.contains("hidden");
    els.sidebar.classList.toggle("hidden", !show);
    $("divider-sidebar").classList.toggle("hidden", !show);
    $("btn-explorer").classList.toggle("active", show);
  }

  function setEditorPanelVisible(show) {
    els.editorHost.classList.toggle("hidden", !show);
    els.tabs.classList.toggle("hidden", !show);
    els.main.classList.toggle("editor-hidden", !show);
    $("btn-editor").classList.toggle("active", show);
    if (show) updateEmptyState();
  }

  function toggleEditorPanel() {
    setEditorPanelVisible(els.editorHost.classList.contains("hidden"));
  }

  // ---- コンテナ (Incus/Docker) ----
  function updateContainerUI() {
    const btn = $("btn-container");
    // アイコンを残すためラベルの span だけを書き換える
    const label = btn.querySelector(".btn-label") || btn;
    if (containerInfo) {
      label.textContent = "📦 " + containerInfo.name;
      btn.classList.add("active");
      els.workspaceLabel.textContent = "📦 " + containerInfo.name;
    } else {
      label.textContent = "コンテナ";
      btn.classList.remove("active");
      els.workspaceLabel.textContent = workspace;
    }
  }

  function containerModal() {
    let m = $("container-modal");
    if (!m) {
      m = document.createElement("div");
      m.id = "container-modal";
      m.className = "modal hidden";
      m.innerHTML =
        '<div class="modal-box">' +
        '<div class="modal-head"><span>コンテナを選択</span>' +
        '<button class="btn small" id="btn-container-close" title="閉じる">×</button></div>' +
        '<div id="container-list" class="container-list"></div>' +
        "</div>";
      document.body.appendChild(m);
      m.addEventListener("mousedown", (e) => { if (e.target === m) closeContainerModal(); });
      $("btn-container-close").onclick = closeContainerModal;
    }
    return m;
  }

  function closeContainerModal() {
    const m = $("container-modal");
    if (m) m.classList.add("hidden");
  }

  function openContainerPicker() {
    const modal = containerModal();
    modal.classList.remove("hidden");
    const list = $("container-list");
    list.innerHTML = '<div class="container-loading">読み込み中…</div>';
    API.get("/api/container/list")
      .then((data) => {
        // サーバーは { containers, errors } を返す（旧形式の配列も一応受け付ける）
        const items = Array.isArray(data) ? data : (data && data.containers) || [];
        const errors = (data && data.errors) || [];
        list.innerHTML = "";
        // コンテナ内にいる場合は「ホストに戻る」を先頭に表示する
        if (containerInfo) {
          const host = document.createElement("div");
          host.className = "container-item host";
          const name = document.createElement("span");
          name.className = "container-item-name";
          name.textContent = "ホストに戻る";
          const badge = document.createElement("span");
          badge.className = "container-item-badge";
          badge.textContent = "host";
          host.append(name, badge);
          host.onclick = () => selectContainer(null);
          list.appendChild(host);
        }
        if (!items.length) {
          const empty = document.createElement("div");
          empty.className = "container-empty";
          empty.textContent = errors.length
            ? "取得に失敗: " + errors.join(" / ")
            : "稼働中のコンテナがありません";
          list.appendChild(empty);
          return;
        }
        for (const c of items) {
          const el = document.createElement("div");
          el.className = "container-item";
          const name = document.createElement("span");
          name.className = "container-item-name";
          name.textContent = c.name;
          const badge = document.createElement("span");
          badge.className = "container-item-badge";
          badge.textContent = c.runtime;
          el.append(name, badge);
          el.onclick = () => selectContainer(c);
          list.appendChild(el);
        }
      })
      .catch((e) => {
        list.innerHTML = "";
        const el = document.createElement("div");
        el.className = "container-empty";
        el.textContent = "一覧の取得に失敗: " + e.message;
        list.appendChild(el);
      });
  }

  async function selectContainer(c) {
    // 切替時はページを再読み込みするため、未保存の編集があれば確認する
    const dirty = Array.from(docs.values()).some((d) => d.dirty);
    if (dirty && !confirm("未保存の変更があります。コンテナを切り替えるとページが再読み込みされ、未保存の変更は失われます。続行しますか？")) return;
    closeContainerModal();
    try {
      if (c) await API.post("/api/container/select", { name: c.name, runtime: c.runtime });
      else await API.post("/api/container/exit", {});
    } catch (e) {
      toast(e.message, true);
      return;
    }
    location.reload();
  }

  // ---- Memo (右上ペインのメモ) ----
  let memoLoaded = false;
  let memoDirty = false;
  let memoAutosaveTimer = null;
  const MEMO_AUTOSAVE_MS = 3000;

  // 未保存の間は Save ボタンを点滅させ、保存されたら通常表示に戻す
  function setMemoDirtyUI() {
    $("btn-memo-save").classList.toggle("dirty", memoDirty);
  }

  // 入力のたびに呼ばれ、数秒後に自動保存する（デバウンス）
  function markMemoDirty() {
    if (!memoDirty) {
      memoDirty = true;
      setMemoDirtyUI();
    }
    clearTimeout(memoAutosaveTimer);
    memoAutosaveTimer = setTimeout(() => saveMemo({ silent: true }), MEMO_AUTOSAVE_MS);
  }

  function showMemoPanel() {
    els.memo.classList.remove("hidden");
    $("btn-memo").classList.add("active");
    syncMemoPanel();
    try { localStorage.setItem(MEMO_VISIBLE_KEY, "1"); } catch {}
    if (!memoLoaded) {
      memoLoaded = true;
      API.memo
        .get()
        .then((d) => {
          els.memoInput.value = d.content || "";
        })
        .catch((e) => toast(e.message, true));
    }
    els.memoInput.focus();
  }

  function hideMemoPanel() {
    els.memo.classList.add("hidden");
    $("btn-memo").classList.remove("active");
    syncMemoPanel();
    try { localStorage.setItem(MEMO_VISIBLE_KEY, "0"); } catch {}
  }

  function toggleMemo() {
    if (els.memo.classList.contains("hidden")) showMemoPanel();
    else hideMemoPanel();
  }

  async function saveMemo({ silent } = {}) {
    clearTimeout(memoAutosaveTimer);
    memoAutosaveTimer = null;
    const content = els.memoInput.value;
    try {
      await API.memo.put(content);
      // 保存中に入力が変わっていたら未保存状態を保つ（次の自動保存に任せる）
      if (els.memoInput.value === content) {
        memoDirty = false;
        setMemoDirtyUI();
      }
      if (!silent) toast("メモを保存しました");
    } catch (e) {
      toast(e.message, true);
      // 失敗時は未保存状態のまま数秒後に自動リトライする
      if (memoDirty) markMemoDirty();
    }
  }

  // ---- Hermes Agent パネル ----
  const HERMES_PANEL_KEY = "selfcode.hermesVisible";
  const HERMES_MODEL_KEY = "selfcode.hermesModel";
  const HERMES_BROWSER_MODE_KEY = "selfcode.hermesBrowserMode";
  let hermesBrowserMode = "headless";
  let hermesStatusCache = null;
  let hermesPollTimer = null;

  function hermesVisible() {
    return !$("hermes").classList.contains("hidden");
  }
  function showHermesPanel() {
    $("hermes").classList.remove("hidden");
    $("divider-hermes").classList.remove("hidden");
    $("btn-hermes").classList.add("active");
    try { localStorage.setItem(HERMES_PANEL_KEY, "1"); } catch {}
    loadHermesStatus();
  }
  function hideHermesPanel() {
    $("hermes").classList.add("hidden");
    $("divider-hermes").classList.add("hidden");
    $("btn-hermes").classList.remove("active");
    try { localStorage.setItem(HERMES_PANEL_KEY, "0"); } catch {}
  }
  function toggleHermesPanel() {
    hermesVisible() ? hideHermesPanel() : showHermesPanel();
  }

  async function loadHermesStatus(showToast) {
    const statusEl = $("hermes-status");
    const logEl = $("hermes-log");
    const logEmptyEl = $("hermes-log-empty");
    try {
      const st = await API.get("/api/hermes/status", undefined, 20000);
      hermesStatusCache = st;
      renderHermesStatus(st);
      const log = st.install && st.install.log ? st.install.log : "";
      if (logEl) {
        logEl.textContent = log;
        logEl.hidden = !log;
      }
      if (logEmptyEl) logEmptyEl.hidden = !!log;
      if (st.install && st.install.running) {
        if (!hermesPollTimer) hermesPollTimer = setInterval(loadHermesStatus, 2000);
      } else if (hermesPollTimer) {
        clearInterval(hermesPollTimer);
        hermesPollTimer = null;
      }
      if (showToast) toast("Hermes の状態を更新しました");
    } catch (e) {
      if (statusEl) statusEl.textContent = "状態を取得できませんでした: " + e.message;
    }
  }

  function renderHermesStatus(st) {
    const statusEl = $("hermes-status");
    const installBtn = $("btn-hermes-install");
    if (!statusEl) return;
    const bits = [];
    if (st.target) bits.push(`対象: コンテナ ${st.target.name} (${st.target.runtime})`);
    else bits.push("対象: ホスト");
    if (st.installed) {
      bits.push("導入状態: インストール済み");
      if (st.version) bits.push("バージョン: " + st.version);
      if (st.binPath) bits.push("CLI: " + st.binPath);
    } else {
      bits.push("導入状態: 未インストール");
    }
    bits.push(st.hasKey ? "Gemini APIキー: 設定済み" : "Gemini APIキー: 未設定");
    if (st.install && st.install.running) bits.push("インストール: 実行中…");
    else if (st.install && st.install.ok === true) bits.push("インストール: 完了");
    else if (st.install && st.install.ok === false) bits.push("インストール: 失敗");
    statusEl.textContent = bits.join("\n");
    if (installBtn) installBtn.disabled = !!(st.install && st.install.running);
    // キー入力欄のプレースホルダ的表示はしない（未入力のまま維持で既存キー保持）
    const keyStatus = $("hermes-key-status");
    if (keyStatus) keyStatus.textContent = st.hasKey ? "保存済みのAPIキーがあります（変更する場合のみ入力して保存）" : "APIキーは未設定です";
    const browserEl = $("hermes-browser-status");
    if (browserEl) {
      const b = st.browser || {};
      const modeLabel = b.mode === "desktop" ? "デスクトップ" : "ヘッドレス";
      if (b.running) {
        browserEl.className = "gh-status ok";
        browserEl.textContent = [`CDP: 稼働中 (${modeLabel})`, b.cdpUrl || "http://localhost:9222", b.version || ""].filter(Boolean).join("\n");
      } else {
        browserEl.className = "gh-status err";
        browserEl.textContent = "CDP: 停止中" + (b.mode ? ` (前回: ${modeLabel})` : "");
      }
    }
  }

  function setHermesBrowserMode(mode) {
    hermesBrowserMode = mode === "desktop" ? "desktop" : "headless";
    try { localStorage.setItem(HERMES_BROWSER_MODE_KEY, hermesBrowserMode); } catch {}
    document.querySelectorAll("#hermes-browser-modes .gh-prof-tab").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.mode === hermesBrowserMode);
    });
  }

  async function startHermesBrowser() {
    const btn = $("btn-hermes-browser-start");
    if (btn) btn.disabled = true;
    try {
      const res = await API.post("/api/hermes/browser/start", { mode: hermesBrowserMode }, undefined, 45000);
      const last = res && res.output ? res.output.split("\n").filter(Boolean).pop() : "";
      toast(last || "CDP ブラウザを起動しました");
      await loadHermesStatus();
    } catch (e) {
      toast(e.message, true);
      await loadHermesStatus();
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function stopHermesBrowser() {
    const btn = $("btn-hermes-browser-stop");
    if (btn) btn.disabled = true;
    try {
      await API.post("/api/hermes/browser/stop", {}, undefined, 25000);
      toast("CDP ブラウザを停止しました");
      await loadHermesStatus();
    } catch (e) {
      toast(e.message, true);
      await loadHermesStatus();
    } finally {
      if (btn) btn.disabled = false;
    }
  }

  async function installHermes() {
    try {
      await API.post("/api/hermes/install", {});
      toast("Hermes のインストールを開始しました");
      loadHermesStatus();
    } catch (e) {
      toast(e.message, true);
    }
  }

  async function saveHermesKey() {
    const input = $("hermes-gemini-key");
    const key = input ? input.value.trim() : "";
    try {
      const res = await API.put("/api/hermes/settings", { geminiApiKey: key });
      if (input) input.value = "";
      toast(res && res.hasKey ? "Gemini APIキーを保存しました" : "Gemini APIキーをクリアしました");
      loadHermesStatus();
    } catch (e) {
      toast(e.message, true);
    }
  }

  async function clearHermesKey() {
    try {
      await API.del("/api/hermes/settings");
      const input = $("hermes-gemini-key");
      if (input) input.value = "";
      toast("Gemini APIキーをクリアしました");
      loadHermesStatus();
    } catch (e) {
      toast(e.message, true);
    }
  }

  function saveHermesModel() {
    const el = $("hermes-model");
    try { localStorage.setItem(HERMES_MODEL_KEY, el ? el.value.trim() : ""); } catch {}
  }

  function hermesLaunchArgs() {
    const el = $("hermes-model");
    const model = el ? el.value.trim() : "";
    saveHermesModel();
    return model ? ["--model", model] : undefined;
  }

  function openHermesInTerminal(args) {
    const wasHidden = els.terminal.classList.contains("hidden");
    showTerminalPanel();
    const pane = activePane();
    if (!pane) return;
    let targetPane = pane;
    if (wasHidden) {
      targetPane = firstPaneIn(termState.root) || pane;
      focusPane(targetPane);
    } else {
      splitPane(pane);
      targetPane = activePane() || pane;
    }
    if (targetPane && !targetPane.running) {
      execPane(targetPane, "hermes", Array.isArray(args) && args.length ? args : undefined);
    }
  }

  // ---- selfcode 再起動 ----
  async function restartSelfcode(skipConfirm) {
    if (!skipConfirm && !confirm("selfcode を再起動しますか？\n未保存の変更は失われる場合があります。")) return false;
    // 再起動の完了は bootId/version の変化で判定する（停止時間は1秒程度と短く、
    // 「応答が止まったか」だけでは再起動の前後を見逃すため）。
    let beforeBoot = null;
    let beforeVer = null;
    try {
      const st = await API.status();
      if (st) {
        beforeBoot = st.bootId || null;
        beforeVer = st.version || null;
      }
    } catch {}
    let restartErr = null;
    try {
      await API.restart();
    } catch (e) {
      // 接続断 = サーバー停止 = 再起動が進行中（復帰待ちはオーバーレイが行う）。
      // ステータス付きエラーは確定失敗とは限らないので bootId 確認に進む。
      if (!e.status) {
        showRestartOverlay();
        return true;
      }
      restartErr = e;
    }
    const restarted = await waitServerRestarted(beforeBoot, beforeVer, 30000);
    if (!restarted) {
      toast((restartErr && restartErr.message) || "再起動に失敗しました", true);
      return false;
    }
    showRestartOverlay();
    return true;
  }

  // サーバーの置き換わり（再起動の完了）または停止中（再起動の進行中）を待つ。
  // bootId か version のどちらかが変われば再起動済み。接続断も進行中とみなす。
  // ずっと同一サーバーが応答し続ければ false（再起動していない＝確定失敗）。
  async function waitServerRestarted(beforeBoot, beforeVer, timeoutMs) {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 3000);
        const r = await fetch("/api/status", { cache: "no-store", signal: ctrl.signal });
        clearTimeout(t);
        if (r.ok) {
          let boot = null;
          let ver = null;
          try {
            const d = await r.json();
            boot = (d && d.bootId) || null;
            ver = (d && d.version) || null;
          } catch {}
          if ((beforeBoot && boot && boot !== beforeBoot) || (beforeVer && ver && ver !== beforeVer)) {
            return true; // 新プロセスに置き換わった
          }
          // 同一サーバーが応答中 → まだ再起動していない。待機を続ける
        }
      } catch {
        return true; // 接続断 = 停止中 = 再起動が進行中（復帰待ちはオーバーレイが行う）
      }
      await new Promise((r) => setTimeout(r, 500));
    }
    return false;
  }

  // ---- selfcode アップデート ----
  // ローカルの変更で pull が失敗した場合は、確認のうえ強制アップデート（reset --hard）で復旧できる
  function isForceUpdatableError(e) {
    if (!e) return false;
    if (e.needForce || e.status === 409) return true;
    return /would be overwritten|local changes|stash them|Your local changes/i.test(e.message || String(e));
  }

  async function updateSelfcode() {
    if (updateRunning) return;
    if (!confirm("selfcode を最新版に更新しますか？\n完了後に自動で再起動します（完了まで数分かかることがあります）。")) return;
    updateRunning = true;
    const ov = showUpdateOverlay();
    try {
      await API.update(false);
      await autoRestartAfterUpdate(ov);
    } catch (e) {
      if (isForceUpdatableError(e)) {
        const ok = confirm(
          "通常のアップデートに失敗しました（ローカルの変更が原因の可能性があります）。\n\n" +
            (e.message || String(e)) +
            "\n\nローカルの変更を破棄して強制的にアップデートしますか？"
        );
        if (ok) {
          try {
            ov.retryForce();
            await API.update(true);
            await autoRestartAfterUpdate(ov);
          } catch (e2) {
            ov.error(e2.message || String(e2));
          }
        } else {
          ov.error(e.message || String(e));
        }
      } else {
        ov.error(e.message || String(e));
      }
    } finally {
      updateRunning = false;
    }
  }

  // アップデート完了後は自動で再起動する。showRestartOverlay が
  // サーバー復帰を待って自動リロード（リフレッシュ）する。
  // 自動再起動に失敗したときだけ手動の「リスタート」ボタンを表示する。
  async function autoRestartAfterUpdate(ov) {
    ov.doneAuto();
    await new Promise((r) => setTimeout(r, 1500));
    hideUpdateOverlay();
    const ok = await restartSelfcode(true);
    if (!ok) {
      showUpdateOverlay().done();
    }
  }

  function showUpdateOverlay() {
    let ov = $("update-overlay");
    if (!ov) {
      ov = document.createElement("div");
      ov.id = "update-overlay";
      ov.className = "hidden";
      ov.innerHTML =
        '<div class="restart-box"><div class="spinner" id="update-spinner"></div>' +
        '<p id="update-message">アップデート中…（完了まで数分かかることがあります）</p>' +
        '<div class="update-actions">' +
        '<button id="btn-update-restart" class="btn primary hidden"><svg class="ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="2" width="20" height="8" rx="2" ry="2"/><rect x="2" y="14" width="20" height="8" rx="2" ry="2"/><line x1="6" y1="6" x2="6.01" y2="6"/><line x1="6" y1="18" x2="6.01" y2="18"/></svg><span>リスタート</span></button>' +
        '<button id="btn-update-close" class="btn hidden">閉じる</button></div></div>';
      document.body.appendChild(ov);
    }
    const spinner = $("update-spinner");
    const msg = $("update-message");
    const restartBtn = $("btn-update-restart");
    const closeBtn = $("btn-update-close");
    spinner.classList.remove("hidden");
    msg.classList.remove("err");
    msg.textContent = "アップデート中…（完了まで数分かかることがあります）";
    restartBtn.classList.add("hidden");
    closeBtn.classList.add("hidden");
    restartBtn.onclick = () => {
      hideUpdateOverlay();
      restartSelfcode(true);
    };
    closeBtn.onclick = hideUpdateOverlay;
    ov.classList.remove("hidden");
    return {
      done() {
        spinner.classList.add("hidden");
        msg.textContent = "アップデートが完了しました。「リスタート」ボタンを押してください。";
        restartBtn.classList.remove("hidden");
        closeBtn.classList.remove("hidden");
      },
      doneAuto() {
        spinner.classList.add("hidden");
        msg.textContent = "アップデートが完了しました。自動で再起動します…";
        restartBtn.classList.add("hidden");
        closeBtn.classList.add("hidden");
      },
      retryForce() {
        spinner.classList.remove("hidden");
        msg.classList.remove("err");
        msg.textContent = "強制アップデート中…（ローカルの変更を破棄しています。完了まで数分かかることがあります）";
        restartBtn.classList.add("hidden");
        closeBtn.classList.add("hidden");
      },
      error(m) {
        spinner.classList.add("hidden");
        msg.classList.add("err");
        msg.textContent = m + "\n（詳細は journalctl -u selfcode を確認してください）";
        closeBtn.classList.remove("hidden");
      },
    };
  }

  function hideUpdateOverlay() {
    const ov = $("update-overlay");
    if (ov) ov.classList.add("hidden");
  }

  function showRestartOverlay() {
    let ov = $("restart-overlay");
    if (!ov) {
      ov = document.createElement("div");
      ov.id = "restart-overlay";
      ov.className = "hidden";
      ov.innerHTML =
        '<div class="restart-box"><div class="spinner"></div><p>selfcode を再起動しています…</p>' +
        '<button id="btn-restart-reload" class="btn hidden">再読み込み</button></div>';
      document.body.appendChild(ov);
    }
    ov.classList.remove("hidden");
    const reloadBtn = $("btn-restart-reload");
    reloadBtn.classList.add("hidden");
    reloadBtn.onclick = () => location.reload();
    let tries = 0;
    const poll = async () => {
      try {
        const ctrl = new AbortController();
        const t = setTimeout(() => ctrl.abort(), 3000);
        const r = await fetch("/api/status", { cache: "no-store", signal: ctrl.signal });
        clearTimeout(t);
        if (r.ok) {
          location.reload();
          return;
        }
      } catch {}
      tries++;
      if (tries >= 60) {
        ov.querySelector("p").textContent = "サーバーが応答しません。手動で再読み込みしてください。";
        reloadBtn.classList.remove("hidden");
        return;
      }
      setTimeout(poll, 1000);
    };
    poll();
  }

  async function boot() {
    // 初回起動 (表示状態の保存がまだ無い) は、エクスプローラ / エディタ /
    // ターミナル / GitHub / メモ の全パネルを開いた状態にする。
    // エクスプローラとエディタは既定で表示。エディタとメモはドラッグで
    // 狭くできる最小幅 (130px / 280px) にする。以後は保持した設定通りに復元する。
    const firstRunLayout =
      localStorage.getItem(TERM_VISIBLE_KEY) === null &&
      localStorage.getItem(MEMO_VISIBLE_KEY) === null &&
      localStorage.getItem("selfcode.githubVisible") === null;
    if (firstRunLayout) {
      try {
        localStorage.setItem(TERM_VISIBLE_KEY, "1");
        localStorage.setItem("selfcode.githubVisible", "1");
        localStorage.setItem(EDITOR_W_KEY, String(EDITOR_W_MIN));
        localStorage.setItem(MEMO_W_KEY, "280");
      } catch {}
      els.memoPanel.style.width = "280px";
    }
    setupMonaco();
    // エディタ領域の大きさが変わったら（ターミナル開閉・高さ変更）説明の表示状態を更新する
    new ResizeObserver(updateEmptyState).observe(els.editorHost);
    initResizers();
    // 表示状態を復元（メモ）。初回は開いた状態にする
    if (firstRunLayout || localStorage.getItem(MEMO_VISIBLE_KEY) === "1") showMemoPanel();
    try {
      const st = await API.status();
      workspace = st.workspace;
      containerInfo = st.container || null;
      termUser = st.termUser || "root";
      termIsRoot = !!st.termIsRoot;
      updateContainerUI();
    } catch (e) {
      console.error(e);
    }
    // termUser が確定してからターミナルを構築する（既定ユーザーを反映するため）
    await setupTerminal();
    updateAllTitles();
    updateAllUserBtns();
    loadTreeState();
    renderTree();

    els.showHidden.addEventListener("change", refreshTree);
    $("btn-refresh").onclick = refreshTree;
    $("btn-tree-collapse").onclick = collapseAll;
    $("btn-container").onclick = openContainerPicker;
    $("btn-new-file").onclick = () => createFile(selectedDir);
    $("btn-new-folder").onclick = () => createFolder(selectedDir);
    $("btn-explorer").onclick = toggleExplorer;
    const imgModal = $("image-modal");
    if (imgModal) {
      $("image-modal-close").onclick = closeImageModal;
      imgModal.addEventListener("click", (e) => { if (e.target === imgModal) closeImageModal(); });
    }
    $("btn-editor").onclick = toggleEditorPanel;
    $("btn-terminal").onclick = toggleTerminal;
    $("btn-freebuff").onclick = openFreebuffTerminal;
    $("btn-cline").onclick = openClineTerminal;
    $("btn-opencode").onclick = openOpencodeTerminal;
    $("btn-oc-update").onclick = updateOpencode;
    $("btn-kilo").onclick = openKiloTerminal;
    $("btn-ag").onclick = openAgTerminal;
    $("btn-copilot").onclick = openCopilotTerminal;
    $("btn-hermes").onclick = toggleHermesPanel;
    $("btn-root").onclick = toggleRootMode;
    $("btn-aisettings").onclick = toggleAiSettings;
    $("btn-aisettings-close").onclick = hideAiSettings;
    $("btn-hermes-close").onclick = hideHermesPanel;
    $("btn-hermes-install").onclick = installHermes;
    $("btn-hermes-refresh").onclick = () => loadHermesStatus(true);
    $("hermes-key-save").onclick = saveHermesKey;
    $("hermes-key-clear").onclick = clearHermesKey;
    $("hermes-key-toggle").onclick = () => {
      const el = $("hermes-gemini-key");
      if (!el) return;
      el.type = el.type === "password" ? "text" : "password";
    };
    $("hermes-model").addEventListener("input", saveHermesModel);
    $("btn-hermes-open").onclick = () => openHermesInTerminal(hermesLaunchArgs());
    $("btn-hermes-browser-start").onclick = startHermesBrowser;
    $("btn-hermes-browser-stop").onclick = stopHermesBrowser;
    document.querySelectorAll("#hermes-browser-modes .gh-prof-tab").forEach((btn) => {
      btn.onclick = () => setHermesBrowserMode(btn.dataset.mode);
    });
    $("btn-ssh-temp").onclick = toggleSshTemp;
    // 「一時SSH」ボタンの状態を復元
    fetch("/api/ssh-temp", { cache: "no-store" })
      .then((r) => r.json())
      .then((j) => {
        sshTempOn = !!j.on;
        $("btn-ssh-temp").classList.toggle("active", sshTempOn);
      })
      .catch(() => {});
    // beacon.sh（共通記憶層）カード: 状態表示と各アクション
    const beaconBtns = beaconButtons();
    if (beaconBtns.refresh) beaconBtns.refresh.onclick = () => loadBeaconStatus(true);
    if (beaconBtns.restart) beaconBtns.restart.onclick = restartBeacon;
    if (beaconBtns.folder) beaconBtns.folder.onclick = openBeaconFolder;
    if (beaconBtns.install) beaconBtns.install.onclick = installBeacon;
    if (beaconBtns.reinstall) beaconBtns.reinstall.onclick = reinstallBeacon;
    if (beaconBtns.stop) beaconBtns.stop.onclick = stopBeacon;
    loadBeaconStatus();
    // 「説明を表示/折りたたむ」ボタン（デフォルト折りたたみ）
    const bindHintToggle = (btnId, boxId) => {
      const btn = $(btnId), box = $(boxId);
      if (!btn || !box) return;
      btn.onclick = () => {
        const collapsed = box.classList.toggle("collapsed");
        box.hidden = collapsed;
        btn.textContent = collapsed ? "▲" : "▼";
        btn.title = collapsed ? "説明を表示" : "説明を折りたたむ";
      };
    };
    bindHintToggle("ais-beacon-hint-toggle", "ais-beacon-hint");
    bindHintToggle("aisettings-ssh-hint-toggle", "aisettings-ssh-hint");
    bindHintToggle("ais-notify-hint-toggle", "ais-notify-hint");
    bindHintToggle("ais-headless-browser-hint-toggle", "ais-headless-browser-hint");
    // ヘッドレスブラウザカード: 状態表示とインストール
    const hbBtns = headlessBrowserButtons();
    if (hbBtns.refresh) hbBtns.refresh.onclick = () => loadHeadlessBrowserStatus(true);
    if (hbBtns.install) hbBtns.install.onclick = installHeadlessBrowser;
    if (hbBtns.font) hbBtns.font.onclick = installJapaneseFont;
    const logClearBtn = $("btn-ai-log-clear");
    if (logClearBtn) logClearBtn.onclick = clearAiLog;
    loadHeadlessBrowserStatus();
    // AI設定パネルの表示状態を復元
    try { if (localStorage.getItem(AI_SETTINGS_KEY) === "1") showAiSettings(); } catch {}
    try { if (localStorage.getItem(HERMES_PANEL_KEY) === "1") showHermesPanel(); } catch {}
    // Hermes の起動時モデルを復元（毎回入力しなくて済むように保存もする）
    try {
      const savedHermesModel = localStorage.getItem(HERMES_MODEL_KEY);
      if (savedHermesModel) $("hermes-model").value = savedHermesModel;
    } catch {}
    // CDP ブラウザの起動モードを復元
    try { setHermesBrowserMode(localStorage.getItem(HERMES_BROWSER_MODE_KEY) || "headless"); } catch {}
    // AI設定パネルの「自動承認」チェックボックス（状態の復元と保存）
    const bindAiSettingCheck = (id, key) => {
      const el = $(id);
      if (!el) return;
      try { el.checked = localStorage.getItem(key) === "1"; } catch {}
      el.addEventListener("change", () => {
        try { localStorage.setItem(key, el.checked ? "1" : "0"); } catch {}
      });
    };
    bindAiSettingCheck("ais-oc-auto", AI_SETTINGS_OC_AUTO_KEY);
    bindAiSettingCheck("ais-oc-standalone", AI_SETTINGS_OC_STANDALONE_KEY);
    bindAiSettingCheck("ais-kilo-auto", AI_SETTINGS_KILO_AUTO_KEY);
    bindAiSettingCheck("ais-freebuff-auto", AI_SETTINGS_FREEBUFF_AUTO_KEY);
    bindAiSettingCheck("ais-agy-auto", AI_SETTINGS_AGY_AUTO_KEY);
    bindAiSettingCheck("ais-copilot-auto", AI_SETTINGS_COPILOT_AUTO_KEY);
    // 通知表示チェックボックス: ON にしたときに通知の許可を求める
    bindAiSettingCheck("ais-notify", NOTIFY_IDLE_KEY);
    const notifyCheck = $("ais-notify");
    if (notifyCheck && "Notification" in window) {
      notifyCheck.addEventListener("change", () => {
        try {
          if (!notifyCheck.checked) return;
          // ブラウザ通知は許可が無くてもページ内トーストで通知するので、
          // チェックは解除せず続行する
          if (!("Notification" in window)) {
            toast("このブラウザは通知未対応のため、ページ内トーストで通知します");
            return;
          }
          if (Notification.permission === "default") {
            Notification.requestPermission().then((perm) => {
              if (perm !== "granted") {
                toast("ブラウザ通知は許可されませんでしたが、タイトル点滅と着信音で通知します");
              } else {
                toast("ブラウザ通知を有効にしました（タブを開いていないときも通知します）");
              }
              refreshNotifyStatus();
            }).catch(() => {});
          } else if (Notification.permission === "denied") {
            toast("ブラウザ通知は拒否されているため、タイトル点滅と着信音で通知します");
          } else {
            toast("ブラウザ通知が有効です（タブを開いていないときも通知します）");
          }
        } catch {}
      });
    }
    // 入力待ち判定の定期チェック
    setInterval(notifyIdleTick, 2000);
    // Service Worker 通知 / 着信音の解錠 / タイトル点滅の解除
    initNotifySW();
    refreshNotifyStatus();
    ["keydown", "pointerdown", "click"].forEach((ev) =>
      window.addEventListener(ev, unlockNotifyAudio)
    );
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) stopFlashTitle();
    });
    window.addEventListener("focus", stopFlashTitle);
    $("btn-term-clear").onclick = () => { const p = activePane(); if (p && p.term) p.term.clear(); };
    $("btn-term-split").onclick = () => splitPane(activePane());
    $("btn-term-refresh").onclick = resetAndCloseTerminal;
    $("btn-memo").onclick = toggleMemo;
    $("btn-memo-save").onclick = saveMemo;
    $("btn-memo-close").onclick = hideMemoPanel;
    $("btn-restart").onclick = () => restartSelfcode();
    $("btn-update").onclick = updateSelfcode;

    els.memoInput.addEventListener("keydown", (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
        e.preventDefault();
        saveMemo();
      }
    });
    els.memoInput.addEventListener("input", markMemoDirty);

    // ページを離れる直前に未保存のメモ・ターミナル構成をベストエフォートで保存する
    window.addEventListener("beforeunload", () => {
      if (memoDirty) API.memo.put(els.memoInput.value).catch(() => {});
      if (termServerSavePending) {
        try {
          fetch("/api/term/state", {
            method: "PUT",
            keepalive: true,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ state: termServerSavePending }),
          }).catch(() => {});
        } catch {}
      }
    });

    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        const imgModal = $("image-modal");
        if (imgModal && !imgModal.classList.contains("hidden")) {
          e.preventDefault();
          closeImageModal();
          return;
        }
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "j") {
        e.preventDefault();
        toggleTerminal();
      }
    });

    window.addEventListener("resize", () => {
      fitAll();
    });

    GithubPanel.init();
  }

  document.addEventListener("DOMContentLoaded", boot);

  return {};
})();
