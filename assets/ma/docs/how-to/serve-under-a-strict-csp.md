# Serve ma under a strict CSP

Serve an app built on ma with a Content Security Policy that allows no inline script and no inline
style, and load nothing from other sites. At the end the browser reports no CSP violations and the
page looks and behaves as it does on the development server.

This is the policy ma's own site uses:

```text
default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'
```

ma's site adds one hash to `style-src`, for the inline opt-in to
[page transitions](move-between-pages.md#before-you-start).

## What ma needs from the policy

- **Fonts from your own origin.** ma's fonts are files in `src/fonts/`, loaded by `ma.css`:
  `font-src 'self'`.
- **Images from `data:` URLs.** Some marks are drawn with SVG data URLs (`<ma-headline organic>`,
  `<ma-mix organic>`), and an ink renderer's band and progress stroke (`<ma-mark>`,
  `<ma-row mark>`) are shown as PNG or SVG data URLs, and light ink (`ma/ink/lite`) draws each mark
  from an SVG data URL. An ink renderer's SVG carries its styling as attributes, so it needs no
  `style-src` either. Allow `img-src 'self' data:`.
- **Light ink's worker from your own origin.** Light ink's canvas output makes its pictures in a
  module worker served beside its code; `script-src 'self'` covers it (or `worker-src 'self'`).
- **Nothing for the components' styles.** Lit applies component styles as constructable
  stylesheets, and components set custom properties through `element.style.setProperty()`.
  Neither is blocked by `style-src 'self'`.

What the policy blocks is in your own pages: a `<script>` without `src` (an import map included),
a `<style>` element and a `style="…"` attribute.

## Steps

1. **Move inline code out of your HTML.** Put every script in a `.js` file loaded with
   `<script type="module" src>`, and every style in a `.css` file. Replace `style="…"` attributes
   with classes. Set custom properties from script with `el.style.setProperty()` if they must
   change at run time.

2. **Bundle your scripts.** The development server resolves `lit` and `ma/…` for you; in
   production nothing does, and an import map is an inline script that this policy blocks. Bundle
   instead:

   ```sh
   npm install --save-dev esbuild
   npx esbuild app.js --bundle --format=esm --minify --outfile=public/app.js
   ```

   With several pages, give each its own entry point and add `--splitting --outdir=public` so they
   share one copy of Lit and ma. ma's own `scripts/site.mjs` does this.

3. **Copy ma's styles and fonts next to your pages,** keeping the folder layout, because
   `ma.css` finds its parts and fonts by relative URLs:

   ```sh
   mkdir -p public
   cp -r node_modules/ma/src public/ma
   cp index.html app.css public/
   ```

   Point the page at the copy:

   ```html
   <link rel="stylesheet" href="ma/ma.css">
   <link rel="stylesheet" href="app.css">
   <script type="module" src="app.js"></script>
   ```

   If you use page transitions, also link `ma/styles/rooms.css`.

4. **Send the header.** With Caddy:

   ```caddy
   example.com {
   	root * /srv/example/public
   	encode zstd gzip
   	file_server
   	header {
   		Content-Security-Policy "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
   		X-Content-Type-Options nosniff
   		Referrer-Policy strict-origin-when-cross-origin
   	}
   }
   ```

   If your host sends no headers of yours, put the policy in
   `<meta http-equiv="Content-Security-Policy" content="…">` at the start of each `<head>`, without
   `frame-ancestors`, which a meta tag ignores. ma's site does this (`scripts/site.mjs` in ma's
   repository).

5. **Give a Storybook its own, looser policy, if you serve one.** Storybook's generated pages need
   inline scripts and styles and frame each other. ma's site gives `/storybook/` pages a policy that
   allows `'unsafe-inline'`, there only. With headers:

   ```caddy
   @app not path /storybook/*
   header @app Content-Security-Policy "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
   @sb path /storybook/*
   header @sb Content-Security-Policy "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'self'"
   ```

## Check it worked

1. Open the served page with DevTools open. The **Console** and the **Issues** panel show no
   "Refused to …" messages, and the **Network** panel shows no blocked or failed requests (fonts
   included).
2. Check the header arrived: in **Network**, select the document and read
   `Content-Security-Policy` under **Response Headers**.
3. To catch violations from script while you test, add this to a module you load, and remove it
   afterwards:

   ```js
   document.addEventListener('securitypolicyviolation', e => console.error('CSP', e.violatedDirective, e.blockedURI));
   ```

4. Use the page: open sheets, submit forms, let a field refuse. Some styles are applied only on
   events, so a clean first load is not the whole check.
