# Adding a new page to the website

The website (agent-of-empires.com) is an Astro site in `website/`. `docs/` is the canonical source; never edit the generated pages under `website/src/pages/`.

1. Create the page in `docs/` with a `# Title` first line.
2. Add a `PAGES` entry (`source`, `dest`, `title`, `description`) in `website/scripts/sync-docs.mjs`. Relative links to synced pages use their website URLs. Relative links to `.md` files in `docs/assets/` or the repository's `assets/` directory are the exception: the build copies the referenced files, preserving subdirectories, and rewrites the links to `/assets/` URLs. Other unpublished `.md` files link to GitHub. Every relative `.md` target must exist; the build checks links in all docs, including unpublished pages.
3. Add a nav entry in `website/src/data/docsNav.ts`. The build fails if a synced page is missing from the nav.

When you remove or rename a page, add a redirect in `website/astro.config.mjs`. Hand-written `*.astro` pages are edited directly.
