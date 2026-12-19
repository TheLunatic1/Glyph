// The page works without this file: every link then leads to GitHub and all
// screens are shown one after another.
"use strict";
document.documentElement.classList.add("js");

const $ = (id) => document.getElementById(id);
const calm = matchMedia("(prefers-reduced-motion: reduce)");

// ---------------------------------------------------------------- Screens ---
{
  const tabs = [...document.querySelectorAll("[role=tab]")];
  const show = (tab, focus) => {
    for (const t of tabs) {
      const on = t === tab;
      t.setAttribute("aria-selected", on);
      t.tabIndex = on ? 0 : -1;
      $(t.getAttribute("aria-controls")).hidden = !on;
    }
    if (focus) {
      tab.focus({ preventScroll: true });
      const bar = tab.parentElement;
      bar.scrollTo({ left: tab.offsetLeft - bar.offsetLeft - 60, behavior: calm.matches ? "auto" : "smooth" });
    }
  };
  tabs.forEach((tab, i) => {
    tab.addEventListener("click", () => show(tab, true));
    tab.addEventListener("keydown", (e) => {
      const to = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: tabs.length - 1 }[e.key];
      if (to === undefined) return;
      e.preventDefault();
      show(tabs[(to + tabs.length) % tabs.length], true);
    });
  });
  show(tabs[0], false);
}

// ----------------------------------------------------------- Agent levels ---
{
  const words = {
    off: "Off: no tools work. Every request from an agent is refused.",
    read: "Read-only: 16 of 36 tools work. The agent can look, including at any file your saved login can read, but not change anything.",
    full: "Full: all 36 tools work. The agent can run any command on every saved server.",
  };
  const set = () => {
    const level = document.querySelector("input[name=level]:checked").value;
    $("tools").dataset.level = level;
    if ($("level-text").textContent !== words[level]) $("level-text").textContent = words[level];
  };
  for (const r of document.querySelectorAll("input[name=level]")) r.addEventListener("change", set);
  set();
}

// ------------------------------------------------------------------- Copy ---
$("copy-install").addEventListener("click", async (e) => {
  const button = e.currentTarget;
  try {
    await navigator.clipboard.writeText($("install-cmd").textContent);
    button.textContent = "Copied";
  } catch {
    getSelection().selectAllChildren($("install-cmd"));
    button.textContent = "Press Ctrl+C";
  }
  setTimeout(() => { button.textContent = "Copy"; }, 2500);
});

// ----------------------------------------------- Newest version, from GitHub ---
{
  const REPO = "https://api.github.com/repos/TheLunatic1/Glyph";
  const WEB = "https://github.com/TheLunatic1/Glyph/releases/";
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
  };
  const date = (iso) => new Date(iso).toLocaleDateString("en-GB", { day: "numeric", month: "long", year: "numeric" });

  // GitHub allows a visitor 60 requests an hour, so answers are kept for ten minutes.
  const get = async (url) => {
    try {
      const kept = JSON.parse(sessionStorage.getItem(url));
      if (kept && Date.now() - kept.at < 600000) return kept.data;
    } catch { /* storage is off or holds something else */ }
    const res = await fetch(url, { headers: { Accept: "application/vnd.github+json" } });
    if (!res.ok) throw new Error(`GitHub answered ${res.status}`);
    const data = await res.json();
    try { sessionStorage.setItem(url, JSON.stringify({ at: Date.now(), data })); } catch { /* not kept */ }
    return data;
  };

  const system = () => {
    const ua = navigator.userAgent;
    if (/Android|iPhone|iPad|Mobile/i.test(ua) || (/Mac/.test(ua) && navigator.maxTouchPoints > 1)) return null;
    if (/Windows/.test(ua)) return ["windows", "win-setup", "Windows"];
    if (/Mac/.test(ua)) return ["mac", "mac-dmg", "macOS"];
    if (/Linux/.test(ua)) return ["linux", "lin-appimage", "Linux"];
    return null;
  };
  const mine = system();
  if (mine) $(`os-${mine[0]}`).classList.add("yours");
  else $("main-download").href = "#download";

  const showReleases = (all) => {
    const releases = all.filter((r) => !r.draft && !r.prerelease && r.html_url.startsWith(WEB));
    const newest = releases[0];
    if (!newest) return;
    const version = newest.tag_name.replace(/^v/, "");

    $("latest-line").textContent = `Version ${version}, released ${date(newest.published_at)}`;
    $("s-version").textContent = version;
    const notes = document.createElement("a");
    notes.href = newest.html_url;
    notes.textContent = "See what changed";
    $("release-line").replaceChildren(`Version ${version} is the newest, released ${date(newest.published_at)}. `, notes);

    for (const [key, pattern] of Object.entries(FILES)) {
      const file = newest.assets.find((a) => pattern.test(a.name));
      const link = document.querySelector(`[data-file=${key}]`);
      if (!file || !file.browser_download_url.startsWith(`${WEB}download/`)) continue;
      link.href = file.browser_download_url;
      const size = document.createElement("span");
      size.className = "size";
      size.textContent = `${(file.size / 1048576).toFixed(file.size < 10485760 ? 1 : 0)} MB`;
      link.append(size);
      if (mine && mine[1] === key) {
        $("main-download").href = file.browser_download_url;
        $("main-download").textContent = `Download for ${mine[2]}`;
      }
    }

    $("history-list").replaceChildren(...releases.slice(0, 5).map((r) => {
      const item = document.createElement("li");
      const link = document.createElement("a");
      link.href = r.html_url;
      const name = document.createElement("b");
      name.textContent = r.tag_name;
      const title = document.createElement("span");
      title.textContent = "What changed";
      const when = document.createElement("span");
      when.textContent = date(r.published_at);
      link.append(name, title, when);
      item.append(link);
      return item;
    }));
    $("history").hidden = false;
  };

  const showRepo = (repo) => {
    $("s-stars").textContent = repo.stargazers_count.toLocaleString("en");
    $("s-forks").textContent = repo.forks_count.toLocaleString("en");
    $("s-pushed").textContent = new Date(repo.pushed_at).toLocaleDateString("en-GB", { day: "numeric", month: "short" });
  };

  // If GitHub can't be reached the page keeps its links to the releases page.
  const releases = get(`${REPO}/releases?per_page=10`).then(showReleases);
  const repo = get(REPO).then(showRepo);
  Promise.all([releases, repo]).then(() => { $("stats").hidden = false; }).catch((e) => console.warn("Live release details are not available:", e.message));
}

// --------------------------------------------- The name, drawn in characters ---
{
  const canvas = $("wordmark");
  const ctx = canvas.getContext("2d");
  const CHARS = "01<>/|=+*#$%&[]{}~_-:;";
  const pick = () => CHARS[Math.floor(Math.random() * CHARS.length)];
  let cells = [], cols = 0, cw = 0, ch = 0, width = 0, pointer = null, visible = true, timer = 0, reveal = 0;

  const paint = (c, colour) => {
    ctx.clearRect(c.x, c.y, cw, ch);
    ctx.fillStyle = colour;
    ctx.fillText(c.char, c.x + cw / 2, c.y + ch / 2);
  };

  const build = () => {
    const ratio = Math.min(devicePixelRatio || 1, 2);
    width = canvas.clientWidth;
    const height = canvas.clientHeight;
    canvas.width = Math.round(width * ratio);
    canvas.height = Math.round(height * ratio);
    cw = width < 700 ? 5 : Math.max(7, width / 170);
    ch = cw * 1.5;
    cols = Math.floor(width / cw);
    const rows = Math.floor(height / ch);

    // Draw the word once, small, and keep the cells it covers.
    const S = 4;
    const mask = document.createElement("canvas");
    mask.width = cols * S;
    mask.height = rows * S;
    const m = mask.getContext("2d", { willReadFrequently: true });
    m.font = '700 200px "IBM Plex Mono", monospace';
    const box = m.measureText("GLYPH");
    const w = box.actualBoundingBoxLeft + box.actualBoundingBoxRight;
    const h = box.actualBoundingBoxAscent + box.actualBoundingBoxDescent;
    m.scale(mask.width / w, mask.height / h);
    m.fillText("GLYPH", box.actualBoundingBoxLeft, box.actualBoundingBoxAscent);
    const px = m.getImageData(0, 0, mask.width, mask.height).data;

    cells = [];
    for (let y = 0; y < rows; y++) {
      for (let x = 0; x < cols; x++) {
        let sum = 0;
        for (let j = 0; j < S; j++) for (let i = 0; i < S; i++) sum += px[((y * S + j) * mask.width + x * S + i) * 4 + 3];
        if (sum / (S * S) > 120) cells.push({ x: x * cw, y: y * ch, char: pick(), hot: false });
      }
    }
    ctx.setTransform(ratio, 0, 0, ratio, 0, 0);
    ctx.font = `700 ${ch * 0.98}px "IBM Plex Mono", monospace`;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.clearRect(0, 0, width, height);
    for (const c of cells) if (c.x < reveal) paint(c, "#a5b4fc");
  };

  const tick = () => {
    if (reveal < width) {
      const from = reveal;
      reveal += width / 14;
      for (const c of cells) if (c.x >= from && c.x < reveal) paint(c, "#a5b4fc");
    }
    const radius = Math.max(46, width / 14);
    for (const c of cells) {
      if (c.x >= reveal) continue;
      const near = pointer && Math.hypot(c.x - pointer.x, c.y - pointer.y) < radius;
      if (near && Math.random() < 0.45) {
        c.char = pick();
        c.hot = true;
        paint(c, "#7df9ff");
      } else if (c.hot && !near && Math.random() < 0.3) {
        c.hot = false;
        paint(c, "#a5b4fc");
      } else if (!near && Math.random() < 0.004) {
        c.char = pick();
        paint(c, "#a5b4fc");
      }
    }
  };

  const run = () => {
    clearInterval(timer);
    if (calm.matches) {
      reveal = Infinity;
      build();
    } else if (visible && !document.hidden) {
      timer = setInterval(tick, 60);
    }
  };

  document.fonts.load('700 20px "IBM Plex Mono"').catch(() => {}).then(() => {
    build();
    run();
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
}
