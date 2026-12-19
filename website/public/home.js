"use strict";

// ---------------------------------------------------------------- Screens ---
{
  const tabs = $$("[role=tab]");
  const show = (tab, focus) => {
    for (const t of tabs) {
      const on = t === tab;
      t.setAttribute("aria-selected", on);
      t.tabIndex = on ? 0 : -1;
      $(t.getAttribute("aria-controls")).hidden = !on;
    }
    if (!focus) return;
    tab.focus({ preventScroll: true });
    const bar = tab.parentElement;
    bar.scrollTo({ left: tab.offsetLeft - bar.offsetLeft - 60, behavior: calm.matches ? "auto" : "smooth" });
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
  for (const r of $$("input[name=level]")) r.addEventListener("change", set);
  set();
}

// --------------------------------------------------- Try the command line ---
// Everything here is made up and runs in the page. The wording and columns
// follow crates/glyph-cli/src (vault_ops.rs and ssh_client.rs).
{
  const out = $("sh-out");
  const input = $("sh-in");
  const pad = (s, n) => String(s).padEnd(n);
  const rule = (n) => "-".repeat(n);

  const servers = [
    ["web-01", "deploy@203.0.113.10:22", "vault-key", "ubuntu", "nginx,eu"],
    ["web-02", "deploy@203.0.113.11:22", "vault-key", "ubuntu", "nginx,us"],
    ["db-primary", "postgres@203.0.113.20:22", "vault-key", "debian", "postgres"],
    ["staging", "deploy@198.51.100.5:22", "password", "fedora", "docker"],
    ["home-nas", "admin@192.0.2.15:22", "password", "debian", "backup"],
  ];
  const containers = [
    ["a1b2c3d4e5f6", "shop-api", "shop/api:4.2.0", "running", "Up 3 days (healthy)"],
    ["b2c3d4e5f6a1", "shop-web", "nginx:1.29-alpine", "running", "Up 3 days"],
    ["c3d4e5f6a1b2", "shop-db", "postgres:17", "running", "Up 3 days (healthy)"],
    ["e5f6a1b2c3d4", "shop-migrate", "shop/migrate:4.2.0", "exited", "Exited (0) 3 days ago"],
  ];
  const files = [["d755", 4096, "config"], ["d755", 4096, "logs"], ["-644", 2148, "compose.yaml"], ["-755", 1890, "deploy.sh"], ["-644", 5410, "README.md"]];
  const find = (name) => {
    const s = servers.find((x) => x[0] === name);
    if (!s) throw new Error(name ? `no demo server called ${name}. Try: glyph-cli ls` : "name a server, for example web-01");
    return s;
  };
  const between = (a, b) => (a + Math.random() * (b - a)).toFixed(1);

  const commands = {
    ls: () => [
      pad("NAME", 13) + pad("TARGET", 27) + pad("AUTH", 12) + pad("OS", 9) + "TAGS", rule(72),
      ...servers.map((s) => pad(s[0], 13) + pad(s[1], 27) + pad(s[2], 12) + pad(s[3], 9) + s[4]),
      "", `Total: ${servers.length} server(s)`,
    ],
    stats: ([name]) => [
      `=== ${name} [OS: ${find(name)[3]}] ===`,
      "Uptime: up 41 days, 6 hours  |  Users: 2  |  Load: 0.84, 0.71, 0.62",
      `CPU: ${between(8, 34)}% (4 cores)  |  RAM: 7354/15986 MB (46.0%)  |  Disk: 61.0%`,
      `Net: Rx ${between(900, 1900)} KB/s  |  Tx ${between(300, 700)} KB/s`,
      "", "Disks:",
      `  ${pad("/", 22)} ${"91G".padStart(7)} / ${pad("158G", 7)} ( 61.0%)`,
      `  ${pad("/srv", 22)} ${"212G".padStart(7)} / ${pad("500G", 7)} ( 45.0%)`,
    ],
    docker: ([name, action, target]) => {
      find(name);
      if (action === "ps") {
        return [pad("ID", 14) + pad("NAME", 14) + pad("IMAGE", 20) + pad("STATE", 9) + "STATUS", rule(78),
          ...containers.map((c) => pad(c[0], 14) + pad(c[1], 14) + pad(c[2], 20) + pad(c[3], 9) + c[4])];
      }
      const did = { start: "Started", stop: "Stopped", restart: "Restarted" }[action];
      if (!did) throw new Error("use ps, start, stop or restart");
      const c = containers.find((x) => x[1] === target);
      if (!c) throw new Error("name a container, for example shop-api");
      [c[3], c[4]] = action === "stop" ? ["exited", "Exited (0) 1 second ago"] : ["running", "Up 1 second"];
      return [`${did} container ${target}.`];
    },
    exec: ([name, ...rest]) => {
      const login = find(name)[1].split("@")[0];
      const cmd = (rest[0] === "--" ? rest.slice(1) : rest).join(" ");
      const answers = { "uptime -p": "up 41 days, 6 hours, 12 minutes", whoami: login, hostname: name, pwd: "/srv/shop" };
      if (!cmd) throw new Error("add a command, for example: glyph-cli exec web-01 -- uptime -p");
      return [Object.hasOwn(answers, cmd) ? answers[cmd] : `(this demo only answers ${Object.keys(answers).join(", ")})`];
    },
    sftp: ([name, action]) => {
      find(name);
      if (action !== "ls") throw new Error("this demo only lists files: glyph-cli sftp web-01 ls /srv/shop");
      return files.map((f) => `${f[0]} ${String(f[1]).padStart(10)} ${f[2]}`);
    },
    tunnel: ([name, flag, spec]) => {
      find(name);
      const m = /^(\d{1,5}):([\w.-]+):(\d{1,5})$/.exec(spec || "");
      if (flag !== "-L" || !m) throw new Error("try: glyph-cli tunnel web-01 -L 8080:127.0.0.1:80");
      return [`Local tunnel active: 127.0.0.1:${m[1]} -> ${m[2]}:${m[3]} [id=L:${m[1]}]`, "Tunnels running. Press Ctrl+C to stop and disconnect.", "(The demo stops it for you.)"];
    },
    help: () => [
      "Commands in this demo:", "  glyph-cli ls", "  glyph-cli stats web-01", "  glyph-cli docker web-01 ps", "  glyph-cli docker web-01 stop shop-api",
      "  glyph-cli exec web-01 -- uptime -p", "  glyph-cli sftp web-01 ls /srv/shop", "  glyph-cli tunnel web-01 -L 8080:127.0.0.1:80", "  clear",
    ],
  };

  const print = (text, kind = "") => out.append(el("div", { className: kind, textContent: text || " " }));
  const history = [];
  let back = 0;
  const run = (text) => {
    const typed = text.trim();
    print(`$ ${typed}`, "cmd");
    if (typed) history.push(typed);
    back = history.length;
    const words = typed.split(/\s+/);
    if (/^glyph(-cli)?$/.test(words[0])) words.shift();
    const name = (words.shift() || (typed ? "help" : "")).replace(/^--/, "");
    if (name === "clear") out.replaceChildren();
    else if (name && !Object.hasOwn(commands, name)) print(`"${name}" isn't in this demo. Type help to see what is.`, "bad");
    else if (name) {
      try {
        for (const l of commands[name](words)) print(l);
      } catch (e) {
        print(`glyph-cli: ${e.message}`, "bad");
      }
    }
    while (out.childElementCount > 300) out.firstChild.remove();
    $("sh-view").scrollTop = $("sh-view").scrollHeight;
  };

  // The example buttons type their command, then run it.
  let typing = 0;
  const type = (text) => {
    clearInterval(typing);
    if (calm.matches) { run(text); return; }
    let n = 0;
    typing = setInterval(() => {
      input.value = text.slice(0, ++n);
      if (n < text.length) return;
      clearInterval(typing);
      input.value = "";
      run(text);
    }, 22);
  };
  $("sh-form").addEventListener("submit", (e) => {
    e.preventDefault();
    clearInterval(typing);
    const text = input.value;
    input.value = "";
    run(text);
  });
  input.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowUp" && e.key !== "ArrowDown") return;
    e.preventDefault();
    back = Math.max(0, Math.min(history.length, back + (e.key === "ArrowUp" ? -1 : 1)));
    input.value = history[back] || "";
  });
  $("sh-view").addEventListener("click", () => { if (!String(getSelection())) input.focus({ preventScroll: true }); });
  for (const b of $$("[data-run]")) b.addEventListener("click", () => type(b.dataset.run));
  run("glyph-cli ls");
}

// --------------------------------------------------- Figures for the code ---
// Fills a w by h box with one tile per item, each as large as its share and as
// close to a square as possible (a "squarified" treemap). Largest item first.
const tile = (items, w, h) => {
  const out = [];
  let x = 0, y = 0, i = 0;
  let left = items.reduce((sum, item) => sum + item.size, 0);
  while (i < items.length) {
    const scale = (w * h) / left;
    const side = Math.min(w, h);
    let row = 0, worst = Infinity, end = i;
    while (end < items.length) {
      const sum = row + items[end].size * scale;
      const deep = sum / side;
      const now = Math.max(items[i].size * scale / deep / deep, deep * deep / (items[end].size * scale));
      if (now > worst) break;
      worst = now; row = sum; end += 1;
    }
    const deep = row / side;
    const across = w >= h;
    for (let at = 0; i < end; i += 1) {
      const long = items[i].size * scale / deep;
      out.push(across ? { item: items[i], x, y: y + at, w: deep, h: long } : { item: items[i], x: x + at, y, w: long, h: deep });
      at += long;
      left -= items[i].size;
    }
    if (across) { x += deep; w -= deep; } else { y += deep; h -= deep; }
  }
  return out;
};
// Whether a name fits when it wraps between words. Plex Mono letters are 0.6 of
// the font size wide.
const fits = (name, size, w, h) => {
  const most = Math.floor(w / size / 0.6);
  let rows = 1, used = -1;
  for (const word of name.split(" ")) {
    if (word.length > most) return false;
    if (used + 1 + word.length > most) { rows += 1; used = word.length; } else used += 1 + word.length;
  }
  return rows * size * 1.3 <= h;
};
const drawFiles = (files) => {
  const draw = (box) => {
    const part = box.dataset.files;
    const w = box.clientWidth, h = box.clientHeight;
    if (!files[part] || !w || !h) return;
    const all = Object.entries(files[part]).sort((a, b) => b[1] - a[1]);
    // Files too small to point at share one tile.
    const enough = all.reduce((sum, f) => sum + f[1], 0) * 900 / (w * h);
    const big = all.filter((f) => f[1] >= enough), small = all.filter((f) => f[1] < enough);
    const items = big.map(([path, size]) => ({
      size, name: path.split("/").pop().replace(".rs", "").replaceAll("_", " "), about: `${path.replace(/^src\//, "")}, ${size.toLocaleString("en")} lines`,
      href: `${REPO}/blob/main/crates/${part}/${path}`,
    }));
    if (small.length) {
      const size = small.reduce((sum, f) => sum + f[1], 0);
      const name = `${small.length} small ${small.length === 1 ? "file" : "files"}`;
      // In a low box a narrow tile would be a sliver.
      const least = h < 200 ? enough * Math.max(1, 30 * Math.min(w, h) / 900) : enough;
      items.push({ size: Math.max(size, least), name, about: `${name}, ${size.toLocaleString("en")} lines`, href: `${REPO}/tree/main/crates/${part}` });
      items.sort((a, b) => b.size - a.size);
    }
    box.replaceChildren(...tile(items, w, h).map((t) => {
      const link = el("a", { href: t.item.href, title: t.item.about, tabIndex: -1 });
      Object.assign(link.style, { left: `${t.x}px`, top: `${t.y}px`, width: `${t.w - 2}px`, height: `${t.h - 2}px` });
      const size = [20, 16, 13, 11].find((s) => fits(t.item.name, s, t.w - 15, t.h - 9));
      if (size) {
        link.textContent = t.item.name;
        link.style.fontSize = `${size}px`;
      }
      return link;
    }));
  };
  const watch = new ResizeObserver((seen) => seen.forEach((s) => draw(s.target)));
  $$("[data-files]").forEach((box) => watch.observe(box));
};

// code.json is counted from the repository on each deploy (update-release.py).
fetch("code.json", { cache: "no-cache" }).then((r) => r.json()).then(({ lines, tests, files }) => {
  const total = Object.values(lines).reduce((a, b) => a + b, 0);
  for (const n of $$("[data-lines]")) {
    const count = n.dataset.lines === "total" ? total : lines[n.dataset.lines];
    if (count) n.textContent = count.toLocaleString("en");
  }
  if (tests) setText("[data-tests]", tests.toLocaleString("en"));
  if (files) drawFiles(files);
}).catch(() => { /* the figures written in the page stay */ });
