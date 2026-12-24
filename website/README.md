# Glyph website

Two static pages, with no framework and no build step. `public/` is the whole site.

| File | What it does |
|---|---|
| `index.html`, `home.js` | Home page: screens, agent levels, the command-line demo |
| `download.html`, `download.js` | Download page: picks a file for the visitor's system, checksums, release notes |
| `early.js`, `site.js`, `style.css` | Shared: navigation, search, release details, the word drawn in characters |
| `linux` | Shell script that adds the Linux package repository: `curl -fsSL https://glyph.nratlabs.com/linux \| sudo sh` |
| `llms.txt`, `robots.txt`, `sitemap.xml` | For AI agents and search engines |
| `releases.json`, `code.json` | Stored release list and code figures, written by `update-release.py` |

The navigation, search box and footer are written out in both pages. Change them in both.

## Look at it locally

```bash
python -m http.server 8080 -d website/public
```

Then open <http://localhost:8080>.

## What updates by itself

| On the page | Where it comes from | When |
|---|---|---|
| Version, release date, download links, sizes, checksums, release notes | GitHub's release list | When a page opens, then every 30 minutes while it is in view |
| Stars, forks, downloads, last code change | GitHub | The same |
| Which Linux systems get the desktop app | The "Linux:" line `release.yml` adds to each release's text | The same |
| Lines of code, the tile for each source file and number of tests | `code.json`, counted from `crates/` | On each deploy |

A new release needs no change here. Changing the version in `Cargo.toml` also deploys the site again.

GitHub answers 60 requests an hour from one address. When it refuses, the pages use their last answer or `releases.json`, and the download page says there may be a newer version. That file is refreshed on each deploy. To refresh it when a release is published, copy the deploy hook address from the site's **Settings** in Render and save it in GitHub under **Settings > Secrets and variables > Actions** as `RENDER_DEPLOY_HOOK_URL`. This is optional.

The download links are matched by file name in `public/site.js` (`FILES`). Change them there if `release.yml` names a file differently. Every link points straight at a file, never at the releases page.

After editing a script or the style sheet, run `python website/update-release.py`. It updates the `?v=` in both pages, which makes browsers fetch the new file. Render runs it on each deploy as well.

## What to update by hand

- Feature text, when the app changes. Every claim must be true of the released app (see rule 12 in `AGENTS.md`).
- The list of Linux systems and their glibc versions (`DISTROS` in `download.js`), when new ones come out.
- The command-line demo in `home.js`, if `glyph-cli` changes what it prints.
- The list of agent tools, when `docs/MCP.md` changes.
- `llms.txt`, when a fact in it changes.
- The address `https://glyph.nratlabs.com`, if the site moves: in the `<head>` of both pages, `robots.txt`, `sitemap.xml` and `llms.txt`.
- The screens in `public/img/`. They show the real interface of 3.0.4 with invented servers and addresses reserved for documentation. Never publish a screen that shows a real server.

## Hosting on Render

`render.yaml` in the repository root describes the site.

1. In Render, choose **New > Blueprint** and connect this repository.
2. Check the list of changes and choose **Deploy Blueprint**.
3. Open the new site's **Settings > Custom Domains**, choose **Add Custom Domain** and enter the subdomain, for example `glyph.example.com`.
4. At your domain provider, add a `CNAME` record: name `glyph`, value the `....onrender.com` address Render shows. Remove any `AAAA` record for that name.
5. Choose **Verify** in Render. The HTTPS certificate is created automatically.

Render deploys again when a push to `main` changes `website/public/`, `website/update-release.py`, `render.yaml` or `Cargo.toml`.

The security policy in `render.yaml` allows only files from the site itself and requests to `api.github.com`. Analytics, outside fonts or embedded videos need a change there first.

## Fonts

IBM Plex Sans and Mono, unmodified Latin files from IBM's `@ibm/plex-sans` 2.0.0 and `@ibm/plex-mono` 2.5.0 packages, under the SIL Open Font License 1.1 (`public/fonts/LICENSE.txt`).
