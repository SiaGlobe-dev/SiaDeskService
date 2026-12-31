/* MIT License · Copyright (c) 2026 Elena Me, SiaGlobe, SiaPLC. Source: siaplc.ru · MANIFEST-CODE-MIT */
/* SiaGlobe © 2026 · Сайт: http://siaplc.ru · Разработчик: Elena Me · https://vk.ru/siaplc · Лицензия: Free · MANIFEST-FOOTER-MIT */
/* Страница отдаётся самой службой: адрес сервера — это адрес страницы.
   Картинка: WebSocket /tiles (плитки JPEG), управление: WebSocket /ws. */
(function () {
  "use strict";

  var el = function (id) { return document.getElementById(id); };
  /* Приложение может открыть страницу в режиме «только смотрю»: /m?access=view */
  var VIEW_ONLY = /[?&]access=view/.test(location.search || '');

  /* Только просмотр — это ИЛИ режим из адреса, ИЛИ роль, которую выдала служба.
     Роль важнее: даже без ?access=view сервер мог выдать view, и ввод всё равно закрыт. */
  function isViewOnly() { return VIEW_ONLY || state.role === "view"; }

  /* --------------------- журнал страницы и перехват ошибок ---------------------
     Задача: любая сетевая или JS-ошибка не теряется, а сразу видна и человеку,
     и в журнале. Через сайт журнал лежит в SiaGlobeNew\temp\siadesk_js.log.
     Пишем GET-ом (картинкой): такой запрос проходит даже тогда, когда POST
     почему-то не доходит до сервера. Напрямую со службы журнала нет — молчим. */
  var PAGE_BASE = (function () {
    var p = location.pathname.replace(/\/+$/, '');
    return (p === '/desk/m') ? '/desk' : '';
  })();

  function plog(text) {
    try {
      if (!PAGE_BASE) return;
      var img = new Image();
      img.src = PAGE_BASE + '/log?msg=' + encodeURIComponent(String(text).slice(0, 500)) + '&t=' + Date.now();
    } catch (e) { }
  }

  /* Красная строка с последней ошибкой — на виду, а не только в консоли. */
  function netErr(text) {
    try {
      var n = el('neterr');
      if (!n) return;
      n.textContent = '⚠ ' + text;
      n.classList.remove('hidden');
    } catch (e) { }
  }

  /* Всё, что упало: 4xx/5xx, обрывы, отказы промисов, ошибки скрипта. */
  window.addEventListener('error', function (e) {
    var where = (e.filename || '') + (e.lineno ? ':' + e.lineno : '');
    var t = 'ОШИБКА JS: ' + (e.message || 'неизвестно') + (where ? ' — ' + where : '');
    plog(t);
    netErr('Ошибка скрипта: ' + (e.message || 'неизвестно'));
  });

  window.addEventListener('unhandledrejection', function (e) {
    var r = e.reason || {};
    var t = 'ОТКАЗ ПРОМИСА: ' + (r.name || '') + ' ' + (r.message || String(r));
    plog(t);
    netErr('Сбой запроса: ' + (r.message || String(r)));
  });

  /* Обёртка fetch: пишем каждый неудачный запрос — адрес, код, время. */
  (function () {
    if (!window.fetch) return;
    var raw = window.fetch.bind(window);
    window.fetch = function (input, init) {
      var url = (typeof input === 'string') ? input : ((input && input.url) || '');
      var method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();
      var t0 = Date.now();
      var p = raw(input, init);
      p.then(function (resp) {
        var dt = Date.now() - t0;
        if (!resp.ok) {
          var line = 'HTTP ' + resp.status + ' ' + method + ' ' + url + ' (' + dt + ' мс)';
          plog(line);
          /* Открытый доступ пробуем молча: 403 здесь — просто «вход по паролю». */
          if (url.indexOf('/api/auth/open') < 0) {
            netErr(method + ' ' + url + ' → ' + resp.status + ' ' + (resp.statusText || ''));
          }
        } else if (dt > 4000) {
          plog('ДОЛГО ' + dt + ' мс: ' + method + ' ' + url);
        }
      }, function (err) {
        var dt = Date.now() - t0;
        var why = (err && (err.name + ': ' + err.message)) || 'нет связи';
        plog('СБОЙ ' + method + ' ' + url + ' (' + dt + ' мс): ' + why);
        netErr('Запрос не прошёл (' + method + ' ' + url + '): ' + why);
      });
      return p;
    };
  })();

  plog('страница загружена ' + location.href + (VIEW_ONLY ? ' (только просмотр)' : ''));
  var state = {
    token: sessionStorage.getItem("siadesk_token") || "",
    login: sessionStorage.getItem("siadesk_login") || "",
    role: sessionStorage.getItem("siadesk_role") || "",
    tiles: null,
    input: null,
    monitor: 0,
    frameW: 0,
    frameH: 0,
    view: { scale: 1, x: 0, y: 0, fit: 1 },
    point: null,
    pressAt: 0,
    pressMoved: false,
    rightTimer: null
  };

  var canvas = el("screen");
  var ctx = canvas.getContext("2d");

  function note(text) {
    var n = el("note");
    if (text) { n.textContent = text; n.classList.remove("hidden"); }
    else { n.classList.add("hidden"); }
  }

  /* ---------- запоминание подключения и входа ---------- */
  /* Один тумблер: сохраняет адрес, логин и пароль. Пароль лежит
     в localStorage телефона в открытом виде — осознанный выбор для тестов. */

  function lsGet(key, fallback) {
    try {
      var v = localStorage.getItem(key);
      return v === null ? fallback : v;
    } catch (e) { return fallback; }
  }

  function lsSet(key, value) {
    try { localStorage.setItem(key, value); } catch (e) { }
  }

  function lsDel(key) {
    try { localStorage.removeItem(key); } catch (e) { }
  }

  function loadPrefs() {
    el("rememberAll").checked = lsGet("siadesk_keep_all", "1") !== "0";

    if (el("rememberAll").checked) {
      el("user").value = lsGet("siadesk_saved_login", "");
      el("pass").value = lsGet("siadesk_saved_pass", "");
      /* Ключ устройства свой у каждого сервера — хранится для этого адреса. */
      el("devkey").value = lsGet("siadesk_saved_devkey", "");
    }
  }

  function savePrefs(user, pass, devkey) {
    var keep = el("rememberAll").checked;

    lsSet("siadesk_keep_all", keep ? "1" : "0");

    if (keep) {
      lsSet("siadesk_server", location.host);
      lsSet("siadesk_saved_login", user);
      lsSet("siadesk_saved_pass", pass);
      lsSet("siadesk_saved_devkey", devkey || "");
    } else {
      lsDel("siadesk_server");
      lsDel("siadesk_saved_login");
      lsDel("siadesk_saved_pass");
      lsDel("siadesk_saved_devkey");
    }
  }

  function err(text) { el("err").textContent = text || ""; }

  /* ------------------------------ связь ------------------------------ */

  function health() {
    return fetch("/api/health", { cache: "no-store" }).then(function (r) { return r.json(); });
  }

  function showServer(info) {
    var srv = el("srv");
    srv.className = "srv ok";
    srv.textContent = "связь есть · служба " + info.version;
  }

  function showServerDown(reason) {
    var srv = el("srv");
    srv.className = "srv bad";
    srv.textContent = "служба не отвечает: " + reason;
  }

  /* ------------------------------ вход ------------------------------ */

  /* Вход по открытому доступу — по нажатию «Подключиться».
     Служба с open_access выдаёт токен без логина и пароля (своя сеть),
     но только когда человек сам попросил: страница сама не входит. */
  function openAccessViaButton(devkey) {
    var button = el("enter");
    button.disabled = true;
    button.textContent = "Вхожу…";
    plog('вход по открытому доступу: поля пустые');

    fetch("/api/auth/open", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode: VIEW_ONLY ? "view" : "" })
    })
      .then(function (r) { return r.json(); })
      .then(function (b) {
        if (!b || !b.ok || !b.token) {
          err("Введите логин и пароль.");
          return;
        }
        state.token = b.token;
        state.login = b.login || "открытый доступ";
        state.role = b.role || "";
        sessionStorage.setItem("siadesk_token", state.token);
        sessionStorage.setItem("siadesk_login", state.login);
        sessionStorage.setItem("siadesk_role", state.role);
        sessionStorage.removeItem("siadesk_logged_out");
        savePrefs("", "", devkey);
        openMain();
      })
      .catch(function (e) {
        plog('ошибка открытого доступа: ' + (e && e.message ? e.message : e));
        err("Ошибка связи: " + (e && e.message ? e.message : e));
      })
      .then(function () {
        button.disabled = false;
        button.textContent = "Подключиться";
      });
  }

  function enter() {
    err("");
    var user = (el("user").value || "").trim();
    var pass = el("pass").value || "";
    var devkey = (el("devkey").value || "").trim();

    /* Пустые логин и пароль — это открытый доступ (своя сеть).
       Вход всё равно только по кнопке: страница сама не подключается. */
    if (!user && !pass) { openAccessViaButton(devkey); return; }

    if (!user || !pass) { err("Заполните логин и пароль."); return; }

    var button = el("enter");
    button.disabled = true;
    button.textContent = "Вхожу…";
    plog('вход начинаю: логин «' + user + '», ключ ' + (devkey ? 'есть' : 'пустой'));

    /* Кнопка обязана разблокироваться в любом случае: и при ошибке, и если
       сервер молчит. Иначе человек видит «Вхожу…» и не может повторить. */
    var finished = false;
    var done = function () {
      if (finished) return;
      finished = true;
      button.disabled = false;
      button.textContent = "Подключиться";
    };
    var timer = setTimeout(function () {
      err("Сервер не ответил за 20 секунд. Проверьте связь и попробуйте ещё раз.");
      done();
    }, 20000);

    var ctrl = null;
    try { if (typeof AbortController !== "undefined") ctrl = new AbortController(); } catch (e) { ctrl = null; }

    fetch("/api/auth/login", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ login: user, password: pass, device_key: devkey, mode: VIEW_ONLY ? "view" : "", client: "desktop-web" }),
      signal: ctrl ? ctrl.signal : undefined
    })
      .then(function (r) {
        /* Читаем как текст: если сервер вернул HTML вместо JSON — покажем код, а не «зависнем». */
        return r.text().then(function (t) { return { status: r.status, text: t }; });
      })
      .then(function (res) {
        plog('ответ входа: ' + res.status + ' ' + String(res.text).slice(0, 160));
        var body = null;
        try { body = JSON.parse(res.text); } catch (e) { body = null; }
        if (!body || !body.ok) {
          var why = (body && body.error) ? body.error : ("сервер ответил " + res.status);
          err("Вход не выполнен: " + why);
          return;
        }
        state.token = body.token || "";
        state.login = body.login || user;
        state.role = body.role || "";
        sessionStorage.setItem("siadesk_token", state.token);
        sessionStorage.setItem("siadesk_login", state.login);
        sessionStorage.setItem("siadesk_role", state.role);
        sessionStorage.removeItem("siadesk_logged_out");
        savePrefs(user, pass, devkey);
        /* Пароль держим на экране, только если просили запоминать всё. */
        if (!el("rememberAll").checked) el("pass").value = "";
        openMain();
      })
      .catch(function (e) {
        plog('ошибка входа: ' + (e && e.message ? e.message : e));
        var aborted = e && (e.name === "AbortError" || /abort/i.test(String(e.message)));
        err(aborted ? "Сервер не ответил. Попробуйте ещё раз." : ("Ошибка связи: " + (e && e.message ? e.message : e)));
      })
      .then(function () { clearTimeout(timer); done(); });
  }

  function leave() {
    plog('выход из сессии');
    closeOsk();
    closeStreams();
    state.token = "";
    state.login = "";
    state.role = "";
    sessionStorage.removeItem("siadesk_token");
    sessionStorage.removeItem("siadesk_login");
    sessionStorage.removeItem("siadesk_role");
    sessionStorage.setItem("siadesk_logged_out", "1");
    el("main").classList.add("hidden");
    el("login").classList.remove("hidden");
    err("");
    /* Вернуть логин, пароль и ключ — чтобы после «Выйти» не вводить заново. */
    loadPrefs();
  }

  /* ------------------------------ экран ------------------------------ */

  function openMain() {
    closeOsk();
    ['user', 'pass', 'devkey'].forEach(function (id) {
      var f = el(id);
      if (f) { try { f.blur(); } catch (e) { } }
    });
    el("login").classList.add("hidden");
    el("main").classList.remove("hidden");
    applyViewOnly();
    updateAccessBadge();
    loadMonitors();
    connectInput();
    connectTiles();
  }

  /* В режиме «только просмотр» страница не рисует прицел, не показывает
     клавиатуру и команды — ввод на ПК не отправляется вообще. */
  function applyViewOnly() {
    document.body.classList.toggle("view-only", isViewOnly());
    if (isViewOnly()) { closeCommands(); closeOsk(); }
  }

  function updateAccessBadge() {
    var view = isViewOnly();
    var badge = el("accessBadge");
    if (!badge) return;
    badge.classList.toggle("view", view);
    badge.title = view ? "Только просмотр (VIEW)" : "Полный доступ: мышь и клавиатура";
    badge.setAttribute("aria-label", badge.title);
    var mouse = badge.querySelector(".ico-mouse");
    var eye = badge.querySelector(".ico-eye");
    if (mouse) mouse.classList.toggle("hidden", view);
    if (eye) eye.classList.toggle("hidden", !view);
  }

  function loadMonitors() {
    var wrap = el("monitorWrap");
    var menu = el("monitorMenu");
    if (!wrap || !menu) return;
    fetch("/api/monitors", { cache: "no-store" })
      .then(function (r) { return r.json(); })
      .then(function (b) {
        var list = (b && b.monitors) || [];
        menu.innerHTML = "";
        if (list.length <= 1) { wrap.classList.add("hidden"); return; }
        wrap.classList.remove("hidden");
        list.forEach(function (m) {
          var btn = document.createElement("button");
          btn.type = "button";
          btn.textContent = String(m.index);
          btn.title = m.name || ("Монитор " + m.index);
          btn.addEventListener("click", function (e) {
            e.stopPropagation();
            selectMonitor(m.index);
          });
          menu.appendChild(btn);
        });
        var all = document.createElement("button");
        all.type = "button";
        all.textContent = "Все";
        all.title = "Все мониторы";
        all.addEventListener("click", function (e) {
          e.stopPropagation();
          selectMonitor(0);
        });
        menu.appendChild(all);
      })
      .catch(function () { wrap.classList.add("hidden"); });
  }

  function selectMonitor(index) {
    state.monitor = index;
    var menu = el("monitorMenu");
    if (menu) menu.classList.add("hidden");
    if (state.tiles) {
      try { state.tiles.close(); } catch (e) { }
      state.tiles = null;
    }
    connectTiles();
    mouseAtCursor();
  }

  var COMMANDS = [
    ["Ctrl+Alt+Del", "RUNCTRLALTDEL"],
    ["Ctrl+A — выделить всё", "RUNCTRLA"],
    ["Ctrl+C — копировать", "RUNCTRLC"],
    ["Ctrl+V — вставить", "RUNCTRLV"],
    ["Ctrl+X — вырезать", "RUNCTRLX"],
    ["Ctrl+Insert — копировать", "RUNCTRLINSERT"],
    ["Shift+Insert — вставить", "RUNSHIFTINSERT"],
    ["Ctrl+плюс — увеличить", "RUNCTRLPLUS"],
    ["Ctrl+минус — уменьшить", "RUNCTRLMINUS"],
    ["Alt+Tab — переключить окно", "RUNALTTAB"],
    ["Win — меню Пуск", "RUNWIN"],
    ["Win+D — рабочий стол", "RUNWIND"],
    ["Ctrl+Shift+Esc — диспетчер", "RUNCTRLSHIFTESC"],
    ["Alt+F4 — закрыть окно", "RUNALTF4"],
    ["Tab — табуляция", "RUNTAB"],
    ["PrtScr — снимок экрана", "RUNPRTSCR"],
    ["Esc — отмена", "RUNESC"]
  ];

  function buildCommands() {
    var grid = el("cmdGrid");
    if (!grid || grid.getAttribute("data-ready") === "1") return;
    COMMANDS.forEach(function (c) {
      var btn = document.createElement("button");
      btn.type = "button";
      btn.textContent = c[0];
      btn.addEventListener("click", function () {
        send(c[1]);
        closeCommands();
      });
      grid.appendChild(btn);
    });
    grid.setAttribute("data-ready", "1");
  }

  function openCommands() {
    if (isViewOnly()) return;
    buildCommands();
    var sheet = el("commandsSheet");
    if (sheet) sheet.classList.remove("hidden");
  }

  function closeCommands() {
    var sheet = el("commandsSheet");
    if (sheet) sheet.classList.add("hidden");
  }

  function wsUrl(path) {
    var proto = location.protocol === "https:" ? "wss://" : "ws://";
    return proto + location.host + path + (path.indexOf("?") < 0 ? "?" : "&") +
      "key=" + encodeURIComponent(state.token);
  }

  /* ---------- управление: /ws ---------- */

  function connectInput() {
    if (isViewOnly()) return;   /* только просмотр: канал ввода не открываем */
    if (state.input && state.input.readyState <= 1) return;
    var ws = new WebSocket(wsUrl("/ws"));
    state.input = ws;
    ws.onclose = function () {
      if (state.input !== ws) return;
      setTimeout(function () { if (state.token) connectInput(); }, 2000);
    };
  }

  function send(line) {
    if (isViewOnly()) return;   /* только просмотр: ввод не передаём вообще */
    if (state.input && state.input.readyState === 1) state.input.send(line);
  }

  /* ---------- картинка: /tiles ---------- */

  function connectTiles() {
    if (state.tiles && state.tiles.readyState <= 1) return;
    note("Соединяюсь с экраном…");

    var ws = new WebSocket(wsUrl("/tiles?cols=8&rows=6&mode=high&scale=1.0&codec=jpeg&draw=1&mon=" + state.monitor));
    ws.binaryType = "arraybuffer";
    state.tiles = ws;

    ws.onmessage = function (event) {
      if (typeof event.data === "string") return;
      parseFrame(new Uint8Array(event.data));
    };

    ws.onclose = function () {
      if (state.tiles !== ws) return;
      note("Поток прерван. Переподключаюсь…");
      setTimeout(function () { if (state.token) connectTiles(); }, 2500);
    };

    ws.onerror = function () {
      if (state.tiles !== ws) return;
      note("Ошибка потока.");
    };
  }

  function closeStreams() {
    [state.tiles, state.input].forEach(function (ws) {
      if (ws) { try { ws.close(); } catch (e) { } }
    });
    state.tiles = null;
    state.input = null;
  }

  function parseFrame(buf) {
    var kind = buf[0];
    var view = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);

    if (kind === 1) {
      state.frameW = view.getUint16(1, true);
      state.frameH = view.getUint16(3, true);
      canvas.width = state.frameW;
      canvas.height = state.frameH;
      fitScreen();
      note("");
      return;
    }

    if (kind === 2) {
      var count = view.getUint16(1, true);
      var offset = 3;
      for (var i = 0; i < count; i++) {
        var x = view.getUint16(offset, true);
        var y = view.getUint16(offset + 2, true);
        var w = view.getUint16(offset + 4, true);
        var h = view.getUint16(offset + 6, true);
        var len = view.getUint32(offset + 8, true);
        offset += 12;
        drawTile(buf.subarray(offset, offset + len), x, y, w, h);
        offset += len;
      }
      return;
    }

    if (kind === 3) {
      // Курсор удалённого ПК: позиция, видимость, тип — пока не рисуем.
      return;
    }
  }

  function drawTile(bytes, x, y, w, h) {
    var blob = new Blob([bytes], { type: "image/jpeg" });
    var url = URL.createObjectURL(blob);
    var img = new Image();
    img.onload = function () {
      ctx.drawImage(img, x, y, w, h);
      URL.revokeObjectURL(url);
    };
    img.onerror = function () { URL.revokeObjectURL(url); };
    img.src = url;
  }

  /* ---------- масштаб и положение ---------- */

  function applyView() {
    var v = state.view;
    canvas.style.width = (canvas.width * v.scale) + "px";
    canvas.style.height = (canvas.height * v.scale) + "px";
    canvas.style.transform = "translate(" + v.x + "px," + v.y + "px)";
  }

  function fitScreen() {
    var stage = el("stage");
    if (!canvas.width || !stage.clientWidth) return;
    var sx = stage.clientWidth / canvas.width;
    var sy = stage.clientHeight / canvas.height;
    var s = Math.min(sx, sy);
    state.view.fit = s;
    state.view.scale = s;
    state.view.x = (stage.clientWidth - canvas.width * s) / 2;
    state.view.y = (stage.clientHeight - canvas.height * s) / 2;
    clampView();
    applyView();
    mouseAtCursor();
  }

  function zoomAt(factor, cx, cy) {
    var v = state.view;
    var next = Math.min(4, Math.max(0.2, v.scale * factor));
    var k = next / v.scale;
    v.x = cx - (cx - v.x) * k;
    v.y = cy - (cy - v.y) * k;
    v.scale = next;
    applyView();
  }

  /* ---------- касания: прицел в центре, картинку двигаем пальцем ---------- */
  /* Курсор удалённого ПК всегда стоит под прицелом в центре окна потока.
     Ведём пальцем — двигается картинка, а значит и точка под прицелом.
     Короткое касание — клик левой кнопкой там, где прицел. */

  function axis(value, size) {
    var v = Math.round(value / size * 65535);
    return Math.min(65535, Math.max(0, v));
  }

  /** Точка кадра, которая сейчас под прицелом (центр окна потока). */
  function centerInFrame() {
    var stage = el("stage");
    var v = state.view;
    return {
      x: (stage.clientWidth / 2 - v.x) / v.scale,
      y: (stage.clientHeight / 2 - v.y) / v.scale
    };
  }

  /** Курсор на удалённом ПК — ровно под прицелом. */
  function mouseAtCursor() {
    if (!canvas.width) return;
    var p = centerInFrame();
    send("m " + axis(p.x, canvas.width) + " " + axis(p.y, canvas.height) + " " + state.monitor);
  }

  function buttonAtCursor(b) {
    if (!canvas.width) return;
    var p = centerInFrame();
    var ax = axis(p.x, canvas.width);
    var ay = axis(p.y, canvas.height);
    send("d " + ax + " " + ay + " " + b + " " + state.monitor);
    send("u " + ax + " " + ay + " " + b + " " + state.monitor);
  }

  /** Границы сдвига. Прицел стоит в центре, поэтому картинку надо уметь
      провести так, чтобы до прицела дошёл ЛЮБОЙ её край — иначе правая полоса
      прокрутки и нижние кнопки остаются недостижимыми. */
  function clampView() {
    var stage = el("stage");
    var v = state.view;
    var w = canvas.width * v.scale;
    var h = canvas.height * v.scale;

    var cx = stage.clientWidth / 2;
    var cy = stage.clientHeight / 2;

    // Левый край кадра может уйти за прицел: v.x = cx.
    // Правый край тоже: v.x = cx - w.
    v.x = Math.min(cx, Math.max(cx - w, v.x));
    v.y = Math.min(cy, Math.max(cy - h, v.y));
  }

  var touches = {};

  function pinchState() {
    return Object.keys(touches).length === 2;
  }

  function pinchInfo() {
    var ids = Object.keys(touches);
    var a = touches[ids[0]], b = touches[ids[1]];
    return {
      dist: Math.hypot(a.x - b.x, a.y - b.y),
      cx: (a.x + b.x) / 2,
      cy: (a.y + b.y) / 2
    };
  }

  var pinch = null;
  var last = null;

  el("stage").addEventListener("pointerdown", function (e) {
    el("stage").setPointerCapture(e.pointerId);
    touches[e.pointerId] = { x: e.clientX, y: e.clientY };

    if (pinchState()) {
      pinch = pinchInfo();
      state.pressMoved = true;
      return;
    }

    state.pressAt = Date.now();
    state.pressMoved = false;
    state.point = { x: e.clientX, y: e.clientY };
    last = { x: e.clientX, y: e.clientY };
    mouseAtCursor();

    state.rightTimer = setTimeout(function () {
      if (!state.pressMoved) {
        state.rightTimer = null;
        buttonAtCursor(2);
      }
    }, 550);
  });

  el("stage").addEventListener("pointermove", function (e) {
    if (!touches[e.pointerId]) return;
    touches[e.pointerId] = { x: e.clientX, y: e.clientY };

    // Два пальца — только зум и сдвиг, без кликов.
    if (pinchState() && pinch) {
      var now = pinchInfo();
      var rect = el("stage").getBoundingClientRect();
      if (pinch.dist > 0) zoomAt(now.dist / pinch.dist, now.cx - rect.left, now.cy - rect.top);
      state.view.x += now.cx - pinch.cx;
      state.view.y += now.cy - pinch.cy;
      clampView();
      applyView();
      pinch = now;
      return;
    }

    // Один палец — двигаем картинку; курсор остаётся под прицелом.
    if (last) {
      state.view.x += e.clientX - last.x;
      state.view.y += e.clientY - last.y;
      last = { x: e.clientX, y: e.clientY };

      if (Math.abs(e.clientX - state.point.x) > 4 || Math.abs(e.clientY - state.point.y) > 4) {
        if (state.rightTimer) { clearTimeout(state.rightTimer); state.rightTimer = null; }
        state.pressMoved = true;
      }

      clampView();
      applyView();
      mouseAtCursor();
    }
  });

  el("stage").addEventListener("pointerup", function (e) {
    delete touches[e.pointerId];
    if (state.rightTimer) { clearTimeout(state.rightTimer); state.rightTimer = null; }

    if (pinchState()) { last = null; return; }
    if (pinch) { pinch = null; last = null; return; }

    if (!state.pressMoved) {
      // Короткое касание — клик левой кнопкой под прицелом.
      mouseAtCursor();
      buttonAtCursor(1);
    }

    last = null;
  });

  el("stage").addEventListener("pointercancel", function (e) {
    delete touches[e.pointerId];
    last = null;
    pinch = null;
    if (state.rightTimer) { clearTimeout(state.rightTimer); state.rightTimer = null; }
  });

  /* ---------- панель управления ---------- */

  el("fit").addEventListener("click", fitScreen);
  el("real").addEventListener("click", function () {
    var stage = el("stage");
    state.view.scale = 1;
    state.view.x = (stage.clientWidth - canvas.width) / 2;
    state.view.y = (stage.clientHeight - canvas.height) / 2;
    clampView();
    applyView();
    mouseAtCursor();
  });

  el("typeKey").addEventListener("click", keyboardFocus);

  el("monitorBtn").addEventListener("click", function (e) {
    e.stopPropagation();
    var menu = el("monitorMenu");
    if (menu) menu.classList.toggle("hidden");
  });

  document.addEventListener("click", function () {
    var menu = el("monitorMenu");
    if (menu) menu.classList.add("hidden");
  });

  el("commandsBtn").addEventListener("click", function (e) {
    e.stopPropagation();
    openCommands();
  });

  el("commandsClose").addEventListener("click", closeCommands);

  el("commandsSheet").addEventListener("click", function (e) {
    if (e.target === el("commandsSheet")) closeCommands();
  });

  /* ---------- собственная клавиатура снизу ----------
     Клавиатура — наложение внутри #main. Она не меняет размер stage,
     не фокусирует поле и не открывает системный IME, поэтому картинка и
     выбранный масштаб остаются на месте. Буквы и знаки уходят штатными
     командами t <Unicode>, служебные клавиши — k <VK> <down|up>. */
  var OSK_ROW = {
    ru: [
      "й ц у к е н г ш щ з х ъ".split(" "),
      "ф ы в а п р о л д ж э".split(" "),
      "ё я ч с м и т ь б ю".split(" ")
    ],
    en: [
      "q w e r t y u i o p".split(" "),
      "a s d f g h j k l".split(" "),
      "z x c v b n m".split(" ")
    ]
  };
  var OSK_SYMBOLS = [
    "1 2 3 4 5 6 7 8 9 0".split(" "),
    "- _ / : ; ( ) & @ \"".split(" "),
    "+ = % ! ? № * ' < >".split(" ")
  ];
  var osk = { open: false, layer: "letters", lang: "ru", shift: false };
  try {
    var oskSaved = localStorage.getItem("siadesk_osk_lang");
    if (oskSaved === "ru" || oskSaved === "en") osk.lang = oskSaved;
  } catch (e) { }

  function oskLangTitle() {
    return osk.lang === "ru" ? "РУС" : "ENG";
  }

  function oskButton(label, cmd, ch, cls, title) {
    var b = document.createElement("button");
    b.type = "button";
    b.className = "osk-key" + (cls ? " " + cls : "");
    b.textContent = label;
    if (cmd) b.setAttribute("data-osk-cmd", cmd);
    if (ch != null) b.setAttribute("data-osk-char", ch);
    if (title) { b.title = title; b.setAttribute("aria-label", title); }
    return b;
  }

  function paintOsk() {
    var box = el("oskRows");
    if (!box) return;
    var isSymbols = osk.layer === "symbols";
    var rows = isSymbols ? OSK_SYMBOLS : OSK_ROW[osk.lang];
    box.innerHTML = "";
    rows.forEach(function (row) {
      var r = document.createElement("div");
      r.className = "osk-row";
      r.style.gridTemplateColumns = "repeat(" + row.length + ",minmax(0,1fr))";
      row.forEach(function (ch) {
        var label = ch;
        if (!isSymbols && osk.shift) label = ch.toUpperCase();
        r.appendChild(oskButton(label, "", ch, "osk-letter", label));
      });
      box.appendChild(r);
    });

    var bottom = document.createElement("div");
    bottom.className = "osk-row osk-bottom";
    bottom.appendChild(oskButton(isSymbols ? "АБВ" : "?123", "layer", null, "osk-fn", isSymbols ? "Буквы" : "Цифры и символы"));
    bottom.appendChild(oskButton(",", "", ",", "", "Запятая"));
    bottom.appendChild(oskButton("Пробел", "", " ", "osk-space", "Пробел"));
    bottom.appendChild(oskButton(".", "", ".", "", "Точка"));
    bottom.appendChild(oskButton("↵", "enter", null, "osk-fn osk-enter", "Enter"));
    box.appendChild(bottom);

    var shift = el("oskShift");
    if (shift) {
      shift.classList.toggle("hidden", isSymbols);
      shift.classList.toggle("on", !isSymbols && osk.shift);
      shift.setAttribute("aria-pressed", osk.shift ? "true" : "false");
    }
    var lang = el("oskLang");
    if (lang) {
      lang.textContent = oskLangTitle();
      lang.classList.toggle("hidden", isSymbols);
    }
  }

  function setOskLayer(layer) {
    osk.layer = layer;
    osk.shift = false;
    paintOsk();
  }

  function typeOskChar(ch) {
    if (!osk.open || isViewOnly()) return;
    var value = ch;
    if (osk.layer === "letters" && osk.shift) value = ch.toUpperCase();
    for (var i = 0; i < value.length; i++) {
      var cp = value.codePointAt(i);
      if (cp > 0xffff) i++;
      send("t " + cp);
    }
    if (osk.layer === "letters" && osk.shift) {
      osk.shift = false;
      paintOsk();
    }
  }

  function pulseOskKey(vk) {
    send("k " + vk + " 1");
    setTimeout(function () { send("k " + vk + " 0"); }, 45);
  }

  var oskRepeatDelay = null;
  var oskRepeatTimer = null;

  function stopOskRepeat() {
    if (oskRepeatDelay) { clearTimeout(oskRepeatDelay); oskRepeatDelay = null; }
    if (oskRepeatTimer) { clearInterval(oskRepeatTimer); oskRepeatTimer = null; }
  }

  function runOskCommand(cmd) {
    if (!osk.open || isViewOnly()) return;
    if (cmd === "layer") { setOskLayer(osk.layer === "symbols" ? "letters" : "symbols"); return; }
    if (cmd === "enter") { pulseOskKey(13); return; }
    if (cmd === "backspace") {
      pulseOskKey(8);
      stopOskRepeat();
      oskRepeatDelay = setTimeout(function () {
        oskRepeatTimer = setInterval(function () { pulseOskKey(8); }, 110);
      }, 450);
    }
  }

  function pressOskButton(button) {
    if (!button) return;
    var ch = button.getAttribute("data-osk-char");
    if (ch != null) { typeOskChar(ch); return; }
    runOskCommand(button.getAttribute("data-osk-cmd"));
  }

  function openOsk(on) {
    if (on && isViewOnly()) return;
    if (on) { osk.layer = "letters"; osk.shift = false; }
    osk.open = !!on;
    if (!osk.open) stopOskRepeat();
    var box = el("keyboard");
    if (box) {
      if (osk.open) paintOsk();
      box.classList.toggle("hidden", !osk.open);
    }
    document.body.classList.toggle("osk-open", osk.open);
    var btn = el("typeKey");
    if (btn) {
      btn.classList.toggle("on", osk.open);
      btn.setAttribute("aria-pressed", osk.open ? "true" : "false");
      btn.setAttribute("aria-expanded", osk.open ? "true" : "false");
    }
    if (osk.open) {
      closeCommands();
      var monitors = el("monitorMenu");
      if (monitors) monitors.classList.add("hidden");
    }
  }

  function closeOsk() { openOsk(false); }

  function hasTouchInput() {
    if (navigator.maxTouchPoints > 0 || "ontouchstart" in window) return true;
    try { return !!(window.matchMedia && window.matchMedia("(pointer: coarse)").matches); } catch (e) { return false; }
  }

  /* На телефоне — только собственная клавиатура. На настольном браузере
     невидимое поле сохраняет ввод с физической клавиатуры. */
  function keyboardFocus() {
    if (isViewOnly()) return;
    if (hasTouchInput()) { openOsk(!osk.open); return; }
    var t = el("typing");
    try { t.focus({ preventScroll: true }); } catch (e) { t.focus(); }
  }

  el("oskShift").addEventListener("click", function () {
    if (osk.layer !== "letters") return;
    osk.shift = !osk.shift;
    paintOsk();
  });
  el("oskLang").addEventListener("click", function () {
    osk.lang = osk.lang === "ru" ? "en" : "ru";
    osk.shift = false;
    try { localStorage.setItem("siadesk_osk_lang", osk.lang); } catch (e) { }
    paintOsk();
  });
  el("oskClose").addEventListener("click", closeOsk);

  /* Backspace — в верхней строке справа. Повтор при удержании работает так же,
     как для нижнего ряда: pointerdown запускает первое нажатие, pointerup
     на window останавливает таймеры. */
  var oskBack = el("oskBack");
  oskBack.addEventListener("pointerdown", function (e) {
    if (e.button !== undefined && e.button !== 0) return;
    e.preventDefault();
    e.stopPropagation();
    pressOskButton(oskBack);
  });
  oskBack.addEventListener("click", function (e) {
    e.preventDefault();
    e.stopPropagation();
    if (e.detail === 0) pressOskButton(oskBack);
  });

  el("oskRows").addEventListener("pointerdown", function (e) {
    var b = e.target && e.target.closest ? e.target.closest("button[data-osk-char],button[data-osk-cmd]") : null;
    if (!b) return;
    e.preventDefault();
    e.stopPropagation();
    pressOskButton(b);
  });
  el("oskRows").addEventListener("click", function (e) {
    var b = e.target && e.target.closest ? e.target.closest("button[data-osk-char],button[data-osk-cmd]") : null;
    if (!b) return;
    e.preventDefault();
    e.stopPropagation();
    /* Мышь/палец уже обработаны по pointerdown; click оставляем для
       активации кнопки с физической клавиатуры (detail === 0). */
    if (e.detail === 0) pressOskButton(b);
  });
  window.addEventListener("pointerup", stopOskRepeat);
  window.addEventListener("pointercancel", stopOskRepeat);
  window.addEventListener("blur", stopOskRepeat);

  function onViewportResize() {
    if (!canvas.width) return;
    fitScreen();
  }

  // Полный экран: кнопка включает и выключает режим; треугольник в углу тоже выходит.
  function setFullscreen(on) {
    if (on) closeOsk();
    document.body.classList.toggle("fullscreen", on);
    var out = el("out");
    if (out) {
      out.title = on ? "Выйти из полного экрана" : "Выйти";
      out.setAttribute("aria-label", out.title);
    }
    setTimeout(fitScreen, 60);
  }

  el("full").addEventListener("click", function () {
    setFullscreen(!document.body.classList.contains("fullscreen"));
  });

  el("exitFull").addEventListener("click", function () { setFullscreen(false); });

  el("typing").addEventListener("input", function (e) {
    var text = e.target.value || "";
    for (var i = 0; i < text.length; i++) send("t " + text.codePointAt(i));
    e.target.value = "";
  });

  el("typing").addEventListener("keydown", function (e) {
    if (e.key === "Enter") { send("k 13 1"); setTimeout(function () { send("k 13 0"); }, 60); e.preventDefault(); }
    if (e.key === "Backspace") { send("k 8 1"); setTimeout(function () { send("k 8 0"); }, 60); e.preventDefault(); }
  });

  /* ------------------------------ запуск ------------------------------ */

  el("enter").addEventListener("click", enter);
  el("out").addEventListener("click", function () {
    if (document.body.classList.contains("fullscreen")) {
      setFullscreen(false);
      return;
    }
    leave();
  });
  el("pass").addEventListener("keydown", function (e) { if (e.key === "Enter") enter(); });
  el("devkey").addEventListener("keydown", function (e) { if (e.key === "Enter") enter(); });

  // Тумблер запоминается сразу: переключил — и так и останется.
  el("rememberAll").addEventListener("change", function () {
    savePrefs((el("user").value || "").trim(), el("pass").value || "", (el("devkey").value || "").trim());
  });

  loadPrefs();

  /* Класс режима ставим сразу: страница входа тоже знает, что она «только просмотр». */
  applyViewOnly();

  window.addEventListener("resize", onViewportResize);
  if (window.visualViewport) window.visualViewport.addEventListener("resize", onViewportResize);

  /* Старт страницы: только проверка связи. Вход начинается ТОЛЬКО кнопкой
     «Подключиться» — ни открытый доступ, ни сохранённый токен сами не входят. */
  function boot() {
    health()
      .then(showServer)
      .catch(function (e) { showServerDown(e.message); });
  }

  boot();
})();
