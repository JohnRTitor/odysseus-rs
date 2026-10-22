# odysseus-ui

## Concern

The Leptos frontend: components, routes, and client state.

**This crate now holds the SSR shell** (T0100–T0106, T0312): the routes, the
`leptos_meta` head tags, the pre-paint theme script, the boot loader, the model
picker, and the PWA registration. The server renders the document; `hydrate.rs`
attaches behaviour to it in the browser.

Two properties of this crate are load-bearing and easy to break:

- **No `style=` attribute, anywhere.** The page is served under
  `style-src 'self'`, and CSP checks style attributes in markup parsed via
  `innerHTML` just as it does in server HTML — so one slipping in is dropped
  silently, leaving an unstyled element and no error. A test scans the crate's
  sources for this, and the scanner is careful about raw strings and lifetimes,
  because a scanner that can be fooled is not a scanner.
- **The favourites key has exactly one definition.** The Python defines
  `FAVORITES_KEY` twice, in two files; a test here fails if a second definition
  appears, so the drift the Python risks is structurally impossible.

The reason this boundary matters more than most: the frontend and the database
are the two halves a browser app most naturally fuses, which is why the whole
data layer is off-limits here rather than merely discouraged.

## Must not import

- `rusqlite`
- `reqwest`
- SQL

Source of truth for this list: the architecture table in `AGENTS.md` §8.