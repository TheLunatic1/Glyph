# Glyph website

Two static pages, with no framework and no build step. `public/` is the whole site.

| File | What it does |
|---|---|
| `index.html`, `home.js` | Home page: screens, agent levels, the command-line demo |
| `download.html`, `download.js` | Download page: picks a file for the visitor's system, checksums, release notes |
| `site.js`, `style.css` | Shared: navigation, search, release details, the word drawn in characters |
| `releases.json` | Stored copy of the release list, written by `update-release.py` |

The navigation, search box and footer are written out in both pages. Change them in both.

## Look at it locally

```bash
python -m http.server 8080 -d website/public
```

Then open <http://localhost:8080>.

## What updates by itself

The version, release date, download links, file sizes, checksums, release notes, stars and forks are read from the GitHub API in the visitor's browser. A new release needs no change here.

GitHub answers 60 requests an hour from one address. When it refuses, the pages use `releases.json` and the download page says there may be a newer version. Render refreshes that file on each deploy. To refresh it yourself, run `python website/update-release.py` and commit the result.

The download links are matched by file name in `public/site.js` (`FILES`). Change them there if `release.yml` names a file differently. Every link points straight at a file, never at the releases page.

## What to update by hand

- Feature text, when the app changes. Every claim must be true of the released app (see rule 12 in `AGENTS.md`).
- The Linux requirements. The desktop app in 3.0.4 needs glibc 2.43 and the command line 2.34, read from the released files. Both depend on the system `release.yml` builds on. They appear in `DISTROS` in `download.js`, in the Linux texts of `download.html` and in one answer on the home page.
- The figures in "Written in Rust" (lines per crate, number of tests). They were counted from the tracked `.rs` files in December 2026.
- The command-line demo in `home.js`, if `glyph-cli` changes what it prints.
- The list of agent tools, when `docs/MCP.md` changes.
- The screens in `public/img/`. They show the real interface of 3.0.4 with invented servers and addresses reserved for documentation. Never publish a screen that shows a real server.

## Hosting on Render

`render.yaml` in the repository root describes the site.

1. In Render, choose **New > Blueprint** and pick this repository.
2. After the first deploy, open the site's **Settings > Custom Domains** and add the subdomain, for example `glyph.example.com`.
3. At your domain provider, add a `CNAME` record: name `glyph`, value the `….onrender.com` address Render shows.
4. Press **Verify** in Render. The HTTPS certificate is created automatically.

Render deploys again when a push to `main` changes `website/public/`, `website/update-release.py` or `render.yaml`.

The security policy in `render.yaml` allows only files from the site itself and requests to `api.github.com`. Analytics, outside fonts or embedded videos need a change there first.

## Fonts

IBM Plex Sans and Mono, unmodified Latin files from IBM's `@ibm/plex-sans` 2.0.0 and `@ibm/plex-mono` 2.5.0 packages, under the SIL Open Font License 1.1 (`public/fonts/LICENSE.txt`).
