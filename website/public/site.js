// Shared by every page: navigation, search, release details and the name drawn
// in characters. The pages stay readable and the downloads work without it.
"use strict";

const $ = (id) => document.getElementById(id);
const $$ = (selector, root = document) => [...root.querySelectorAll(selector)];
const el = (tag, props = {}, ...children) => {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
};
const calm = matchMedia("(prefers-reduced-motion: reduce)");
const REPO = "https://github.com/TheLunatic1/Glyph";
const HOME = document.body.dataset.page === "home" ? "" : "./";

const copyText = async (text, button) => {
  if (button.dataset.busy) return;
  const label = button.textContent;
  button.dataset.busy = "1";
  try {
    await navigator.clipboard.writeText(text);
    button.textContent = "Copied";
  } catch {
    button.textContent = "Copy failed";
  }
  setTimeout(() => { button.textContent = label; delete button.dataset.busy; }, 1800);
};
for (const b of $$("[data-copy]")) b.addEventListener("click", () => copyText($(b.dataset.copy).textContent, b));

// ------------------------------------------------------- Visitor's system ---
const OS_NAMES = { windows: "Windows", mac: "macOS", linux: "Linux" };
const detectSystem = async () => {
  const ua = navigator.userAgent;
  const found = { os: null, arm: /aarch64|arm64/i.test(ua), phone: false, distro: null };
  if (document.documentElement.classList.contains("phone")) found.phone = true; // set in early.js
  else if (/Windows/.test(ua)) found.os = "windows";
  else if (/Mac/.test(ua)) found.os = "mac";
  else if (/Linux|X11/.test(ua) && !/CrOS/.test(ua)) found.os = "linux";
  // Only some browsers name the distribution, and none give its version.
  const named = /Ubuntu|Fedora|Debian|Arch/.exec(ua);
  if (found.os === "linux" && named) found.distro = named[0].toLowerCase();
  try {
    const more = await navigator.userAgentData.getHighEntropyValues(["architecture"]);
    if (more.architecture === "arm") found.arm = true;
  } catch { /* this browser does not say */ }
  return found;
};
detectSystem().then((sys) => {
  if (sys.os) for (const n of $$("[data-os]")) n.textContent = ` for ${OS_NAMES[sys.os]}`;
});

// --------------------------------------------------------------- Releases ---
const FILES = {
  "win-setup": /^Glyph-Setup-.+\.exe$/,
  "win-exe": /-windows-x64\.exe$/,
  "win-zip": /-windows-x64\.zip$/,
  "win-cli": /-windows-x64-cli\.exe$/,
  "mac-dmg": /-macos-universal\.dmg$/,
  "mac-zip": /-macos-universal\.zip$/,
  "mac-cli": /-macos-universal-cli\.tar\.gz$/,
  "lin-appimage": /-linux-x64\.AppImage$/,
  "lin-tar": /-linux-x64\.tar\.gz$/,
  "lin-cli": /-linux-x64-cli\.tar\.gz$/,
  "lin-deb": /^glyph-ssh_.*_amd64\.deb$/,
  "lin-rpm": /^glyph-ssh-.*\.x86_64\.rpm$/,
  "lin-arch": /^glyph-ssh-.*-x86_64\.pkg\.tar\.zst$/,
};
const versionOf = (release) => release.tag_name.replace(/^v/, "");
const dateOf = (iso) => new Date(iso).toLocaleDateString("en-GB", { day: "numeric", month: "long", year: "numeric" });
const sizeOf = (bytes) => `${(bytes / 1048576).toFixed(bytes < 10485760 ? 1 : 0)} MB`;
const fileOf = (release, key) => release.assets.find((a) => FILES[key].test(a.name));

const usable = (list) => list.filter((r) => !r.draft && !r.prerelease
  && r.html_url.startsWith(`${REPO}/releases/`)
  && r.assets.length && r.assets.every((a) => a.browser_download_url.startsWith(`${REPO}/releases/download/`)));

// A page asks GitHub when it opens, then every half hour while it is being
// looked at. GitHub allows 60 questions an hour per address, shared with the app's
// update check, so this uses only 4.
const FRESH = 1800000;
const api = async (path, trim) => {
  const key = `glyph:${path}`;
  let kept = null;
  try { kept = JSON.parse(localStorage.getItem(key)); } catch { /* storage is off */ }
  if (kept && Date.now() - kept.at < FRESH - 5000) return kept.data;
  try {
    const answer = await fetch(`https://api.github.com/repos/TheLunatic1/Glyph${path}`);
    if (!answer.ok) throw new Error(`GitHub answered ${answer.status}`);
    const data = trim(await answer.json());
    try { localStorage.setItem(key, JSON.stringify({ at: Date.now(), data })); } catch { /* not kept */ }
    return data;
  } catch (e) {
    // An older answer, up to a day, still helps.
    if (kept && Date.now() - kept.at < 86400000) return kept.data;
    throw e;
  }
};
const trimRepo = ({ stargazers_count, forks_count, pushed_at }) => ({ stargazers_count, forks_count, pushed_at });
const trimReleases = (list) => list.map(({ tag_name, html_url, published_at, draft, prerelease, body, assets }, i) => ({
  tag_name, html_url, published_at, draft, prerelease,
  body: i < 5 ? body || "" : "",
  assets: assets.map(({ name, size, digest, browser_download_url, download_count }) => ({ name, size, digest, browser_download_url, download_count })),
}));

// A release says which C library its Linux files need ("glibc 2.35"). Releases
// up to 3.0.4 do not; that desktop app needs 2.43.
const glibcOf = (release) => (/^\*\*Linux:\*\*.*?glibc (\d+\.\d+)/m.exec(release.body) || [])[1] || "2.43";

const setText = (selector, text) => {
  for (const n of $$(selector)) if (n.textContent !== text) n.textContent = text;
};

// Each function in onReleases gets the copy stored on this site first, then
// GitHub's answer. Every link therefore works even if GitHub does not reply.
const onReleases = [];
let shown = [];
const showReleases = (list, live) => { shown = list; for (const f of onReleases) f(list, live); };
const refresh = async () => {
  api("", trimRepo).then((repo) => {
    setText("[data-stars]", repo.stargazers_count.toLocaleString("en"));
    setText("[data-forks]", repo.forks_count.toLocaleString("en"));
    setText("[data-pushed]", dateOf(repo.pushed_at));
    for (const n of $$("[data-needs-repo]")) n.hidden = false;
  }).catch(() => { /* these figures stay as they are, or hidden */ });
  try {
    const all = await api("/releases?per_page=100", trimReleases);
    const fresh = usable(all);
    if (!fresh.length) throw new Error("no release");
    // The answer kept by this browser can be older than the copy on this site.
    const older = shown.length && new Date(fresh[0].published_at) < new Date(shown[0].published_at);
    showReleases(older ? shown : fresh, true);
    const count = all.flatMap((r) => r.assets).filter((f) => !/\.(yml|txt|blockmap)$/.test(f.name)).reduce((sum, f) => sum + f.download_count, 0);
    setText("[data-downloads]", count.toLocaleString("en"));
    for (const n of $$("[data-needs-downloads]")) n.hidden = false;
  } catch {
    if (shown.length) showReleases(shown, false);
  }
};

onReleases.push(([newest]) => {
  setText("[data-version]", versionOf(newest));
  setText("[data-released]", dateOf(newest.published_at));
  setText("[data-glibc]", glibcOf(newest));
  for (const a of $$("a[data-file]")) {
    const file = fileOf(newest, a.dataset.file);
    if (!file) continue;
    a.href = file.browser_download_url;
    const size = a.querySelector(".size");
    if (size) size.textContent = sizeOf(file.size);
  }
});

// The page's own script, loaded after this one, adds its functions first.
addEventListener("DOMContentLoaded", async () => {
  document.documentElement.classList.add("ready");
  try {
    const stored = usable(await (await fetch("releases.json", { cache: "no-cache" })).json());
    if (stored.length) showReleases(stored, null);
  } catch { /* use GitHub alone */ }
  await refresh();
  let last = Date.now();
  const again = () => {
    if (document.hidden || Date.now() - last < FRESH) return;
    last = Date.now();
    refresh();
  };
  setInterval(again, 30000);
  document.addEventListener("visibilitychange", again);
});

// ------------------------------------------------------------- Navigation ---
const NOISE = "01<>/|=+*#$%&[]{}~_-:;";
const noise = () => NOISE[Math.floor(Math.random() * NOISE.length)];

// Letters pass through random characters and settle, like the big word.
const scramble = (node) => {
  if (calm.matches || node.dataset.busy) return;
  const text = node.textContent;
  let step = 0;
  node.dataset.busy = "1";
  const timer = setInterval(() => {
    step += 0.6;
    node.textContent = [...text].map((c, i) => (i < step || c === " " ? c : noise())).join("");
    if (step < text.length) return;
    clearInterval(timer);
    node.textContent = text;
    delete node.dataset.busy;
  }, 28);
};
for (const a of $$("[data-scramble]")) {
  const word = a.querySelector("span");
  if (!a.hasAttribute("aria-label")) a.setAttribute("aria-label", word.textContent);
  a.addEventListener("pointerenter", () => scramble(word));
}

{
  const bar = $("nav-links");
  const marker = $("nav-marker");
  const links = $$("a", bar);
  let current = null;
  const move = (a) => {
    for (const l of links) l.classList.toggle("lit", l === a);
    marker.style.opacity = a ? 1 : 0;
    marker.classList.toggle("hot", a !== current);
    if (!a) return;
    marker.style.width = `${a.offsetWidth}px`;
    marker.style.transform = `translateX(${a.offsetLeft}px)`;
  };
  for (const a of links) {
    a.addEventListener("pointerenter", () => move(a));
    a.addEventListener("focus", () => move(a));
  }
  bar.addEventListener("pointerleave", () => move(current));
  bar.addEventListener("focusout", () => move(current));

  // Which section is on screen, and how far down the page the visitor is.
  const spots = document.body.dataset.page === "home" ? links.map((a) => [a, document.getElementById(a.hash.slice(1))]) : [];
  const progress = $("progress");
  let queued = false;
  const update = () => {
    queued = false;
    const room = document.documentElement.scrollHeight - innerHeight;
    progress.style.transform = `scaleX(${room > 0 ? Math.min(1, scrollY / room) : 0})`;
    let on = null;
    for (const [a, s] of spots) {
      const box = s.getBoundingClientRect();
      if (box.top < innerHeight * 0.4 && box.bottom > innerHeight * 0.4) on = a;
    }
    if (on === current) return;
    current = on;
    for (const a of links) {
      if (a === on) a.setAttribute("aria-current", "true"); else a.removeAttribute("aria-current");
    }
    if (!bar.matches(":hover")) move(on);
  };
  addEventListener("scroll", () => { if (!queued) { queued = true; requestAnimationFrame(update); } }, { passive: true });
  addEventListener("resize", () => { update(); move(current); });
  document.fonts.ready.then(() => { update(); move(current); });

  const menu = $("menu");
  const toggle = $("menu-button");
  const open = (on) => {
    menu.hidden = !on;
    toggle.setAttribute("aria-expanded", on);
    toggle.textContent = on ? "Close" : "Menu";
    document.body.classList.toggle("locked", on);
  };
  toggle.addEventListener("click", () => open(menu.hidden));
  menu.addEventListener("click", (e) => { if (e.target.closest("a,button")) open(false); });
  addEventListener("keydown", (e) => { if (e.key === "Escape" && !menu.hidden) { open(false); toggle.focus(); } });
  matchMedia("(min-width: 1101px)").addEventListener("change", (e) => { if (e.matches) open(false); });
}

// ------------------------------------------- Search, as in the app (Ctrl+K) ---
{
  const ITEMS = [
    ["Download Glyph", "Picks the right file for your computer", "download.html"],
    ["Download for Windows", "Installer, single file or zip", "download.html#windows"],
    ["Download for macOS", "Apple silicon and Intel", "download.html#mac"],
    ["Download for Linux", "Arch, Fedora, Ubuntu, Debian and others", "download.html#linux"],
    ["What's new", "Notes for the newest version", "download.html#notes"],
    ["Checksums and all files", "Every file in the release", "download.html#files"],
    ["Screens", "Real screenshots of every page", `${HOME}#tour`],
    ["Features", "Servers, terminal, files, containers, tunnels", `${HOME}#features`],
    ["Try the command line", "Type glyph-cli commands in the page", `${HOME}#try`],
    ["AI agents", "MCP server, access levels and all 36 tools", `${HOME}#agents`],
    ["Security", "What is encrypted and what isn't", `${HOME}#security`],
    ["Written in Rust", "How the app is built", `${HOME}#rust`],
    ["Keyboard shortcuts", "Copy, paste, search and more", `${HOME}#keys`],
    ["Source code", "Repository, building, contributing", `${HOME}#source`],
    ["Questions", "Price, sync, phone app, updates", `${HOME}#faq`],
    ["GitHub repository", "TheLunatic1/Glyph", REPO],
    ["Report a bug", "Open an issue on GitHub", `${REPO}/issues`],
    ["Agent guide", "docs/MCP.md on GitHub", `${REPO}/blob/main/docs/MCP.md`],
    ["Glyph Mobile", "The separate Android app", "https://github.com/TheLunatic1/glyph-app"],
  ];
  const box = $("search");
  const input = $("search-input");
  const list = $("search-list");
  let shown = [], at = 0;

  const mark = () => {
    $$("[role=option]", list).forEach((row, i) => row.setAttribute("aria-selected", i === at));
    if (shown.length) {
      input.setAttribute("aria-activedescendant", `search-${at}`);
      $(`search-${at}`).scrollIntoView({ block: "nearest" });
    } else input.removeAttribute("aria-activedescendant");
  };
  const draw = () => {
    const words = input.value.toLowerCase().split(/\s+/).filter(Boolean);
    shown = ITEMS.filter((i) => words.every((w) => `${i[0]} ${i[1]}`.toLowerCase().includes(w)));
    list.replaceChildren(...shown.map((item, i) => {
      const link = el("a", { href: item[2], tabIndex: -1 }, el("b", { textContent: item[0] }), el("span", { textContent: item[1] }));
      const row = el("li", { id: `search-${i}` }, link);
      row.setAttribute("role", "option");
      row.addEventListener("pointermove", () => { if (at !== i) { at = i; mark(); } });
      link.addEventListener("click", () => box.close());
      return row;
    }));
    if (!shown.length) list.append(el("li", { className: "none", textContent: "Nothing found. Try linux or files." }));
    mark();
  };
  const open = () => {
    if (box.open) return;
    input.value = "";
    at = 0;
    box.showModal();
    draw();
    input.focus();
  };
  input.addEventListener("input", () => { at = 0; draw(); });
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (shown.length) at = (at + (e.key === "ArrowDown" ? 1 : -1) + shown.length) % shown.length;
      mark();
    } else if (e.key === "Enter" && shown.length) {
      e.preventDefault();
      $(`search-${at}`).firstChild.click();
    }
  });
  box.addEventListener("click", (e) => { if (e.target === box) box.close(); });
  for (const b of $$("[data-search]")) b.addEventListener("click", open);
  addEventListener("keydown", (e) => {
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey && e.key.toLowerCase() === "k") {
      e.preventDefault();
      if (box.open) box.close(); else open();
    }
  });
  if (/Mac/.test(navigator.userAgent)) for (const k of $$("[data-mod]")) k.textContent = "Cmd";
}

// --------------------------------------------- A word drawn in characters ---
const drawWord = (canvas, first, ink) => {
  const HOT = "#fb923c";
  const ctx = canvas.getContext("2d");
  let word = first, cells = [], cw = 0, ch = 0, width = 0, pointer = null, visible = false, timer = 0, reveal = 0;

  const paint = (c, colour) => {
    ctx.clearRect(c.x, c.y, cw, ch);
    ctx.fillStyle = colour;
    ctx.fillText(c.char, c.x + cw / 2, c.y + ch / 2);
  };
  const build = () => {
    const ratio = Math.min(devicePixelRatio || 1, 2);
    width = canvas.clientWidth;
    const height = canvas.clientHeight;
    if (!width || !height) return;
    canvas.width = Math.round(width * ratio);
    canvas.height = Math.round(height * ratio);
    cw = width < 700 ? 5 : Math.max(7, width / 170);
    ch = cw * 1.5;
    const cols = Math.floor(width / cw), rows = Math.floor(height / ch);

    // Draw the word once, small, and keep the cells it covers.
    const S = 4;
    const mask = el("canvas", { width: cols * S, height: rows * S });
    const m = mask.getContext("2d", { willReadFrequently: true });
    m.font = '700 200px "IBM Plex Mono", monospace';
    const box = m.measureText(word);
    const w = box.actualBoundingBoxLeft + box.actualBoundingBoxRight;
    const h = box.actualBoundingBoxAscent + box.actualBoundingBoxDescent;
    m.scale(mask.width / Math.max(w, 1), mask.height / Math.max(h, 1));
    m.fillText(word, box.actualBoundingBoxLeft, box.actualBoundingBoxAscent);
    const px = m.getImageData(0, 0, mask.width, mask.height).data;
    cells = [];
    for (let y = 0; y < rows; y++) {
      for (let x = 0; x < cols; x++) {
        let sum = 0;
        for (let j = 0; j < S; j++) for (let i = 0; i < S; i++) sum += px[((y * S + j) * mask.width + x * S + i) * 4 + 3];
        if (sum / (S * S) > 120) cells.push({ x: x * cw, y: y * ch, char: noise(), hot: false });
      }
    }
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
    ctx.font = `700 ${ch * 0.98}px "IBM Plex Mono", monospace`;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.clearRect(0, 0, width, height);
    for (const c of cells) if (c.x < reveal) paint(c, ink);
  };
  const tick = () => {
    if (reveal < width) {
      const from = reveal;
      reveal += width / 14;
      for (const c of cells) if (c.x >= from && c.x < reveal) paint(c, ink);
    }
    const radius = Math.max(56, width / 10);
    for (const c of cells) {
      if (c.x >= reveal) continue;
      const near = pointer && Math.hypot(c.x - pointer.x, c.y - pointer.y) < radius;
      if (near && Math.random() < 0.6) {
        c.char = noise();
        c.hot = true;
        paint(c, HOT);
      } else if (c.hot && !near && Math.random() < 0.3) {
        c.hot = false;
        paint(c, ink);
      } else if (!near && Math.random() < 0.004) {
        c.char = noise();
        paint(c, ink);
      }
    }
  };
  const run = () => {
    clearInterval(timer);
    if (calm.matches) {
      reveal = Infinity;
      build();
    } else if (visible && !document.hidden) timer = setInterval(tick, 60);
  };
  document.fonts.load('700 20px "IBM Plex Mono"').catch(() => {}).then(() => {
    build();
    let last = canvas.clientWidth;
    new ResizeObserver(() => {
      if (canvas.clientWidth === last) return;
      last = canvas.clientWidth;
      reveal = Infinity;
      build();
    }).observe(canvas);
    new IntersectionObserver(([e]) => { visible = e.isIntersecting; run(); }).observe(canvas);
    document.addEventListener("visibilitychange", run);
    calm.addEventListener("change", run);
  });
  canvas.addEventListener("pointermove", (e) => { pointer = { x: e.offsetX, y: e.offsetY }; });
  canvas.addEventListener("pointerleave", () => { pointer = null; });
  return (text) => { word = text; reveal = calm.matches ? Infinity : 0; build(); };
};
if ($("wordmark")) drawWord($("wordmark"), "GLYPH", "#a5b4fc");
{
  const write = drawWord($("foot-word"), "GLYPH", "#818cf8");
  $("foot-input").addEventListener("input", (e) => write(e.target.value.trim().toUpperCase() || "GLYPH"));
}
