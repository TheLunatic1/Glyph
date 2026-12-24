"use strict";

// The C library (glibc) each system has. Compared with what the newest release
// needs, this decides between the desktop app and the command line.
const DISTROS = {
  arch: { name: "Arch, Manjaro and EndeavourOS", glibc: 2.44, install: "sudo pacman -Syu glyph-ssh", fuse: "sudo pacman -S fuse3" },
  fedora: { name: "Fedora 44 and newer", glibc: 2.43, install: "sudo dnf install glyph-ssh", fuse: "sudo dnf install fuse3" },
  ubuntu: { name: "Ubuntu 26.04 and newer", glibc: 2.43, install: "sudo apt install glyph-ssh", fuse: "sudo apt install fuse3" },
  debian: { name: "Debian testing", glibc: 2.43, install: "sudo apt install glyph-ssh", fuse: "sudo apt install fuse3" },
  "fedora-old": { name: "Fedora 42 and 43", glibc: 2.41, install: "sudo dnf install glyph-ssh", fuse: "sudo dnf install fuse3" },
  "ubuntu-old": { name: "Ubuntu 22.04 and 24.04", glibc: 2.35, install: "sudo apt install glyph-ssh", fuse: "sudo apt install fuse3" },
  "debian-old": { name: "Debian 12 and 13", glibc: 2.36, install: "sudo apt install glyph-ssh", fuse: "sudo apt install fuse3" },
  mint: { name: "Linux Mint 22", glibc: 2.39, install: "sudo apt install glyph-ssh", fuse: "sudo apt install fuse3" },
  other: { name: "other systems", glibc: null },
};
const ABOUT = {
  "win-setup": ["Windows", "Installer with the app, command line and agent server"],
  "win-exe": ["Windows", "The app as one file, no installation"],
  "win-zip": ["Windows", "All three programs"],
  "win-cli": ["Windows", "Command line only"],
  "mac-dmg": ["macOS", "Disk image"],
  "mac-zip": ["macOS", "The app, with the command line and agent server inside"],
  "mac-cli": ["macOS", "Command line only"],
  "lin-appimage": ["Linux", "The app as one file, no installation"],
  "lin-tar": ["Linux", "All three programs"],
  "lin-cli": ["Linux", "Command line only"],
  "lin-deb": ["Linux", "Package for Ubuntu, Debian and Mint"],
  "lin-rpm": ["Linux", "Package for Fedora and openSUSE"],
  "lin-arch": ["Linux", "Package for Arch and Manjaro"],
};

{
  const tabs = $$("[data-system]");
  let mine = null;
  let newest = null;
  const code = (text) => el("code", { textContent: text });

  // ------------------------------------------------------------- Linux ---
  const linkLinux = () => {
    const link = $("lin-main");
    const file = newest && fileOf(newest, link.dataset.file);
    if (!file) return;
    link.href = file.browser_download_url;
    link.querySelector(".size").textContent = sizeOf(file.size);
  };
  const showDistro = () => {
    const picked = document.querySelector("input[name=distro]:checked");
    $("lin-result").hidden = !picked;
    $("lin-ask").hidden = Boolean(picked);
    if (!picked) return;
    const d = DISTROS[picked.value];
    const need = newest ? glibcOf(newest) : "2.43";
    const cli = d.glibc !== null && d.glibc < Number(need);
    // Releases up to 3.0.8 have no packages.
    $("lin-package").hidden = cli || !d.install || !newest || !fileOf(newest, "lin-deb");
    if (d.install) $("cmd-package").textContent = d.install;
    $("lin-main").dataset.file = cli ? "lin-cli" : "lin-appimage";
    $("lin-label").textContent = cli ? "Download the command line" : "Download the AppImage";
    $("lin-why").textContent = {
      app: `The right file for ${d.name}. It runs without installing.`,
      cli: `The desktop app in this release needs a newer system than ${d.name}. The command line works there, and has a full-screen keyboard interface.`,
      ask: `Run ldd --version first. The desktop app needs glibc ${need} or newer. Systems without glibc, such as Alpine, can't run it.`,
    }[d.glibc === null ? "ask" : cli ? "cli" : "app"];
    const steps = cli ? [
      ["Unpack it ", code("tar xzf Glyph-*-linux-x64-cli.tar.gz")],
      ["Start it ", code("./glyph-cli")],
    ] : [
      ["Allow it to run ", code("chmod +x Glyph-*.AppImage")],
      ["Open it ", code("./Glyph-*.AppImage")],
      d.fuse ? ["Only if it says FUSE is missing ", code(d.fuse)] : ["If it says FUSE is missing, install your system's fuse3 package"],
    ];
    $("lin-steps").replaceChildren(...steps.map((parts) => el("li", {}, ...parts)));
    linkLinux();
  };
  for (const r of $$("input[name=distro]")) {
    r.addEventListener("change", () => {
      try { localStorage.setItem("glyph:distro", r.value); } catch { /* not kept */ }
      showDistro();
    });
  }

  // ----------------------------------------------------------- Systems ---
  const select = (os, focus) => {
    for (const t of tabs) {
      const on = t.dataset.system === os;
      t.setAttribute("aria-selected", on);
      t.tabIndex = on ? 0 : -1;
      $(`panel-${t.dataset.system}`).hidden = !on;
      if (on && focus) t.focus({ preventScroll: true });
    }
    // Always two lines, so the page below does not move.
    $("dl-title").replaceChildren(...(mine === os
      ? ["Glyph for your ", el("br"), os === "mac" ? "Mac" : `${OS_NAMES[os]} computer`]
      : ["Glyph for ", el("br"), OS_NAMES[os]]));
  };
  tabs.forEach((t, i) => {
    t.addEventListener("click", () => select(t.dataset.system, true));
    t.addEventListener("keydown", (e) => {
      const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key];
      if (!step) return;
      e.preventDefault();
      select(tabs[(i + step + tabs.length) % tabs.length].dataset.system, true);
    });
  });
  const asked = () => ({ "#windows": "windows", "#mac": "mac", "#linux": "linux" })[location.hash];
  addEventListener("hashchange", () => { if (asked()) select(asked()); });
  select(asked() || "windows");

  detectSystem().then((sys) => {
    mine = sys.os;
    if (sys.os) $(`mine-${sys.os}`).hidden = false;
    select(asked() || sys.os || "windows");
    const note = $("dl-note");
    if (!sys.os && !sys.phone) note.textContent = "We couldn't tell which system you use. Choose it below.";
    else if (sys.arm && sys.os === "linux") note.textContent = "Your computer has an ARM processor. The Linux files are for x64 only, so they won't run on it.";
    else if (sys.arm && sys.os === "windows") note.textContent = "Your computer has an ARM processor. Glyph is built for x64. Windows 11 on ARM can run x64 apps, but Glyph isn't tested that way.";
    note.hidden = !note.textContent;

    let kept = null;
    try { kept = localStorage.getItem("glyph:distro"); } catch { /* storage is off */ }
    if (!Object.hasOwn(DISTROS, kept || "")) kept = sys.distro === "arch" ? "arch" : null;
    if (kept) document.querySelector(`input[name=distro][value="${kept}"]`).checked = true;
    else if (sys.distro) $("lin-ask").textContent = `Your browser says ${sys.distro[0].toUpperCase()}${sys.distro.slice(1)}, but not which version. Choose it to get the right commands.`;
    showDistro();
  });

  // After a click, say what is happening.
  document.addEventListener("click", (e) => {
    const link = e.target.closest("a[data-file]");
    if (!link) return;
    $("started").textContent = `Downloading ${link.href.split("/").pop()}. If nothing happens, select it again.`;
    $("started").hidden = false;
  });

  // ------------------------------------------------ Files and checksums ---
  let listed = "";
  const showFiles = () => {
    const key = newest.assets.map((f) => f.name + f.digest).join();
    if (key === listed) return;
    listed = key;
    $("file-rows").replaceChildren(...Object.entries(ABOUT).flatMap(([key, [os, what]]) => {
      const file = fileOf(newest, key);
      if (!file) return [];
      const link = el("a", { href: file.browser_download_url, textContent: file.name });
      link.dataset.file = key;
      const hash = (file.digest || "").replace(/^sha256:/, "");
      const copy = el("button", { type: "button", title: hash, textContent: hash ? "Copy SHA-256" : "Not listed", disabled: !hash });
      copy.setAttribute("aria-label", `Copy the SHA-256 of ${file.name}`);
      copy.addEventListener("click", () => copyText(hash, copy));
      return [el("li", {}, el("b", { textContent: os }), el("div", {}, link, el("span", { textContent: what })), el("i", { textContent: sizeOf(file.size) }), copy)];
    }));
  };

  // ------------------------------------------------------ Release notes ---
  // The notes use a little Markdown. Their words are only ever added as text.
  const inline = (text) => {
    const parts = [];
    const pattern = /\*\*(.+?)\*\*|`([^`]+)`|\[([^\]]+)\]\((https:\/\/github\.com\/[^)\s]+)\)|\*([^*\s][^*]*)\*/g;
    let from = 0;
    for (const m of text.matchAll(pattern)) {
      parts.push(text.slice(from, m.index));
      if (m[1]) parts.push(el("b", {}, ...inline(m[1])));
      else if (m[2]) parts.push(el("code", { textContent: m[2] }));
      else if (m[3]) parts.push(el("a", { href: m[4], textContent: m[3] }));
      else parts.push(el("em", { textContent: m[5] }));
      from = m.index + m[0].length;
    }
    parts.push(text.slice(from));
    return parts.filter((p) => p !== "");
  };
  const notes = (body) => {
    const nodes = [];
    let list = null, section = null;
    const add = (node) => { if (section) section.append(node); else nodes.push(node); };
    for (const raw of body.split(/\r?\n/)) {
      const t = raw.trim();
      const item = /^[-*] (.+)/.exec(t);
      if (item) {
        if (!list) add(list = el("ul"));
        list.append(el("li", {}, ...inline(item[1])));
        continue;
      }
      list = null;
      if (!t || /^(#{1,2} |<|\||---|\*\*Full Changelog)/.test(t)) continue;
      const head = /^#{3,6} (.+)/.exec(t);
      if (head) nodes.push(section = el("details", {}, el("summary", {}, el("h3", {}, ...inline(head[1])), el("span"))));
      else add(el("p", { className: t.startsWith(">") ? "callout" : "" }, ...inline(t.replace(/^>\s?/, ""))));
    }
    for (const d of nodes) {
      const n = d.matches("details") ? d.querySelectorAll("li").length : 0;
      if (n) d.querySelector("summary span").textContent = `${n} item${n === 1 ? "" : "s"}`;
    }
    return nodes.length ? nodes : [el("p", { textContent: "No notes were written for this version." })];
  };
  let drawn = "";
  const showNotes = (releases) => {
    const key = releases.map((r) => r.tag_name).join() + newest.body;
    if (key === drawn) return;
    drawn = key;
    const title = (/^## .*?[\d.]+\s*[\u2014\u2013-]\s*(.+)/m.exec(newest.body) || [])[1] || "";
    $("note-title").textContent = title.replace(/[*`]/g, "");
    $("note-body").replaceChildren(...notes(newest.body));
    const earlier = releases.slice(1, 5);
    $("older").hidden = !earlier.length;
    $("older-list").replaceChildren(...earlier.map((r) => el("li", {}, el("a", { href: r.html_url }, el("b", { textContent: versionOf(r) }), el("span", { textContent: dateOf(r.published_at) })))));
  };

  onReleases.push((releases, live) => {
    newest = releases[0];
    showDistro();
    showFiles();
    showNotes(releases);
    $("dl-state").textContent = live === false
      ? `Version ${versionOf(newest)}. GitHub didn't answer just now, so there may be a newer one.`
      : `Version ${versionOf(newest)}, released ${dateOf(newest.published_at)}`;
  });
}
