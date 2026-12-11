# Wheelhouse's docs site

The product docs at [getwheelhouse.dev](https://getwheelhouse.dev):
[Astro](https://astro.build) with [Starlight](https://starlight.astro.build),
themed like the app (Cloudflare's Kumo colors, Inter, System/Light/Dark).
Static files, served by a Cloudflare Worker.

```sh
just site           # hot reload on http://localhost:4321
just check-site     # types, the CSP's tests, a build that fails on any warning,
                    # and every page's CSP checked (part of just check)
```

Node 22.23.4 or later, which Astro 7 needs; `.nvmrc` pins the one it's
tested on.

## Where things are

| | |
| --- | --- |
| `src/content/docs/` | The pages. The path is the URL: `features/review.mdx` is `/features/review/`. |
| `astro.config.mjs` | The sidebar and the site's URL |
| `src/integrations/csp.mjs` | Each page's Content Security Policy, from its own inline scripts and styles |
| `scripts/check-csp.mjs`, `test/` | The CSP checked after a build, and its tests |
| `src/styles/theme.css` | Kumo's colors laid onto Starlight's, light and dark |
| `src/components/Shot.astro` | A screenshot from `../docs/images`, the right one for the theme |
| `public/_headers` | The response headers Cloudflare sends with every file |
| `wrangler.jsonc` | The Worker that serves `dist/` |

Screenshots aren't copied: `<Shot name="mac-inbox" alt="…" />` reads
`docs/images/mac-inbox-light.png` and `-dark.png`, the README's own, so
`just screenshots` updates both. A missing name fails the build.

The pages are written for people using Wheelhouse. The repo's `docs/*.md`
and `DESIGN.md` stay the design and the protocol; when a feature changes,
change both.

## Cloudflare

A Workers project connected to `captjt/wheelhouse` (Workers Builds), serving
`dist/` as static assets. `wrangler.jsonc` says so; without it, `wrangler
deploy` configures the project itself, adding Astro's Cloudflare adapter and
server rendering, and the build fails.

The dashboard holds the rest. Check these on the Worker, under
**Settings → Build** unless the table says otherwise:

| Setting | Value |
| --- | --- |
| Production branch (**Branch control**) | `main` |
| **Enable Preview Builds** (**Branch control**) | On: a push to any other branch builds a Preview |
| Root directory | `site` |
| Build command | `npm run build` (dependencies install from the lockfile first) |
| Deploy command | `npx wrangler deploy` (the `wrangler` pinned in `package.json`) |
| Preview command | `npx wrangler preview` (an open beta command in Wrangler 4.160.1), the default for Worker Previews. If it says `npx wrangler versions upload`, the Worker predates them: the **Set up Worker Previews** banner switches it, once, and it can't be switched back. Until then a branch gets a Version URL per build, not a Preview of its own |
| **Build watch paths** | Include `site/*` and `docs/images/*`, so a change to the Rust or the Mac app doesn't rebuild the site |
| Node | `site/.nvmrc`, 24.22.1 (Astro 7 needs 22.23.4 or later) |
| Preview URLs (**Settings → Domains & Routes**) | On. `preview_urls` in `wrangler.jsonc` turns them on at the next deploy from `main` |
| Custom domain (**Settings → Domains & Routes**) | `getwheelhouse.dev` |

The build clones the whole repo, so `../docs/images` is there at build time.

A branch's Preview is the same Worker, `wheelhouse`, not a second one: it
serves that branch's `dist/` with the same 404 page, trailing slashes and
`_headers`, at `<preview>-wheelhouse.<subdomain>.workers.dev`, the Preview
named after the branch. It's public to anyone with the URL, like the site.
Two things in `wrangler.jsonc` make it work: the `previews` block, without
which `npx wrangler preview` stops, and `preview_urls`, without which the
Preview builds but has no URL. The first branch Preview with a URL comes
after `main` has deployed with both.

`npx wrangler deploy --dry-run` and `npx wrangler versions upload --dry-run`
after a build check the config without deploying. `npx wrangler preview`
has no dry run and needs a Cloudflare login. A missing page gets
`dist/404.html` with a 404 status, and `/start/install` serves
`/start/install/`.

Headers: after the build, `src/integrations/csp.mjs` writes a `<meta>` CSP
into every page with a hash of each of its inline scripts and styles, so a
script nobody wrote can't run. `public/_headers` adds `frame-ancestors`, HSTS
and the rest, which a `<meta>` can't carry.

Keep two Cloudflare features off for this hostname, or the CSP blocks them
and the site breaks: **Web Analytics**' automatic injection (its beacon is a
script from another origin) and **Rocket Loader** (it rewrites inline scripts,
so their hashes no longer match).
