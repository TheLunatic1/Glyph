# Glyph website

A static page: HTML, CSS and one script, with no framework and no build step. `public/` is the whole site.

## Look at it locally

```bash
python -m http.server 8080 -d website/public
```

Then open <http://localhost:8080>.

## What updates by itself

The version, release date, download links, file sizes, recent versions, stars and forks are read from the GitHub API in the visitor's browser. A new release needs no change here. If GitHub cannot be reached, the download links go to the releases page.

The download links are matched by file name in `public/main.js` (`FILES`). Change them there if `release.yml` names a file differently.

## What to update by hand

- Feature text, when the app changes. Every claim must be true of the released app (see rule 12 in `AGENTS.md`).
- The list of agent tools, when `docs/MCP.md` changes.
- The screens in `public/img/`. They show the real interface of 3.0.4 with invented servers and addresses reserved for documentation. Never publish a screen that shows a real server.

## Hosting on Render

`render.yaml` in the repository root describes the site.

1. In Render, choose **New > Blueprint** and pick this repository.
2. After the first deploy, open the site's **Settings > Custom Domains** and add the subdomain, for example `glyph.example.com`.
3. At your domain provider, add a `CNAME` record: name `glyph`, value the `….onrender.com` address Render shows.
4. Press **Verify** in Render. The HTTPS certificate is created automatically.

Render deploys again when a push to `main` changes `website/public/` or `render.yaml`.

The security policy in `render.yaml` allows only files from the site itself and requests to `api.github.com`. Analytics, outside fonts or embedded videos need a change there first.

## Fonts

IBM Plex Sans and Mono, unmodified Latin files from IBM's `@ibm/plex-sans` 2.0.0 and `@ibm/plex-mono` 2.5.0 packages, under the SIL Open Font License 1.1 (`public/fonts/LICENSE.txt`).
