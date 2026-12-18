# Inspection Lens — inline diagnostics for OpenIDEA

Draws each diagnostic at the end of the line it belongs to — coloured by
severity, with the line's background faintly tinted and a Markdown hover card
carrying the problem details and **Reveal** buttons — the way JetBrains'
Inspection Lens and VS Code's Error Lens do it.

![Every style in demo/app.py: an unused import (weak), a class name that breaks the convention (style suggestion), a mutable default argument (warning), a misspelt word (typo) and an undefined name (error), each with its own colour](docs/styles.png)

Everything in the screenshots comes from [`demo/`](demo) — a throwaway project
whose problems are deliberate. Open it to see the same thing:

```sh
git clone https://github.com/muutot/openidea-inspection-lens
# Settings › Plugins › Install Plugin from Disk… and pick the clone,
# then open the clone's demo/ folder.
```

Version 0.2.0 is built against OpenIDEA v0.1.61 (plugin API 1.24). It asks for
the low-risk `editor.read` capability so it can list the window's open editors
and decorate only those files; updating from 0.1.x therefore shows a permission
review. If annotations do not appear right after installation, open or focus a
file — or run **Inspection Lens: Refresh** — once.

## What it draws

One annotation per line, at the end of the code: the first message, then
`· +N more` when the line has more. When **Highlight problem lines** is on, a
faint bar in the severity colour covers the text of the line behind it. The
host renders the annotation out of flow, so it neither stretches the line nor
moves the caret, and it sits after the git hint and before the inline blame.

Hovering the annotation shows the card selected by **Hover mode**:

- **Full** — a Markdown card with the category, tool, rule id, the full message
  and every related location, plus up to four action buttons: **Reveal** opens
  the problem's range, and **Open file:line** buttons jump to related places.
- **Message only** — a plain tooltip with the message text.
- **Disabled** — no hover card.

The actions come from plugin API 1.21 (`ActionableDecoration`), so they run the
plugin's hidden `reveal` command and need no extra capability.

| Style | Category | What produces it in the demo |
| --- | --- | --- |
| `error` | Errors, Syntax errors, Server problems | `print(row, label, undefined_name)` — the Python server finds no `label` |
| `warning` | Warnings | `def report(rows, extra=[])` — ruff `B006`, a mutable default |
| `weak` | Weak warnings (`unnecessary`, `deprecated`) | `import os`, `unused_variable = 1` — ruff `F401` / `F841` |
| `info` | Information, Style, Debugger, Agent | `class badName` — ruff `N801`, a naming convention |
| `typo` | Typos | the comment in `app.py`, `notes.md` — the Spelling inspection |
| `muted` | Other, and every annotation with **Use editor font** off | the second screenshot below |

The colours are the Color Scheme attributes of the same kind (Settings › Editor
› Color Scheme › General › Errors and Warnings: Error, Warning, Weak warning,
Typo), so recolouring there recolours both the code and its annotation. Line
backgrounds use fixed low-alpha tints per severity so they stay readable in
light and dark themes.

![The same file with Use editor font off: every annotation is muted](docs/styles-muted.png)

It also shows the two ways a line-end chain is laid out: the `no usages` /
`1 usage` hints from the IDE's code vision come first, then the annotation, and
the git blame follows when the file is in a repository.

## Toggle visibility

**Inspection Lens: Toggle Visibility** is in the editor right-click menu and
the **Tools** menu (and Find Action). Hiding clears every annotation and pauses
all plugin work until it is run again, which refreshes annotations from the
current snapshot.

## Performance

- Only files open in the invoking window — plus files that still carry a
  decoration from earlier — are rendered. A project with thousands of problems
  in closed files costs nothing per event. A file opened later is decorated as
  soon as `file-opened` arrives.
- Settings, diagnostics, UTF-16 line ends and the last pushed decoration list
  are cached per file. A problems refresh skips every clean file whose
  diagnostics did not change: no file read, no rendering, no decoration call.
- Settings are read once, then only on `settings-changed` or the **Refresh**
  command; a settings change re-renders the open files from cache without
  re-reading the Problems snapshot.
- `file-opened` reads only that file's diagnostics (`problems(Some(path))`) and
  re-reads its text; `file-closed` withdraws that file's set. `editor-focused`
  and `file-saved` no longer wake the plugin — saving republishes diagnostics,
  which arrives as `problems-changed`.
- The decoration list is pushed to the host only when it differs from what the
  host already holds, and the persisted path list is written only when it
  changes.

## Settings

![The plugin's settings page, with a style sample per severity](docs/settings-severities.png)

The page mirrors PyCharm's Inspection Lens: Appearance / Behavior / Shown
Severities.

| Group            | Setting                   | Effect                                                                                                                   |
| ---------------- | ------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| Appearance       | Use editor font           | Severity colours on; off draws every message muted.                                                                       |
| Appearance       | Highlight problem lines   | Tint the background of each line with a visible problem (default on).                                                     |
| Appearance       | Max description length    | Truncate long messages with an ellipsis (0 = unlimited).                                                                  |
| Behavior         | Hover mode                | `Disabled`, a plain message-only tooltip, or the full Markdown card with Reveal buttons.                                  |
| Shown Severities | 11 categories             | Agent / Errors / Warnings / Debugger suggestions / Information / Weak warnings / Server problems / Syntax errors / Typos / Style suggestions / Other — one category per diagnostic, with an example in its own style. |

## Limitations

- The host's decoration API has no click binding on the annotation itself and
  no control over its font: hovering shows the card, while clicking a line-end
  annotation does nothing. Quick-fix and intention popups are not exposed to
  plugins. The two PyCharm click-mode strings are kept in the settings values
  for continuity and map to the full card and the message-only tooltip.
- Actions in a hover card run one of the plugin's declared commands; they
  cannot run IDE actions, open a URL or start an agent without asking for more
  capabilities (see below).
- Plugins cannot write their own settings, so the page's Reset discards staged
  edits only.
- Needs plugin API 1.24 (`engines.openidea = "^1.24"`): Markdown hover cards
  (1.16), decoration colours (1.17), hover-card actions (1.21), hidden
  commands (1.22) and the `editor.read` capability listing open editors. That
  API ships in [OpenIDEA v0.1.61](https://github.com/l0ng-ai/openidea/releases/tag/v0.1.61);
  the SDK tag in `Cargo.toml` is `v0.1.61`.
- Remote projects: plugins see the Problems snapshot of the machine they run on.

## Ideas / not implemented

- **Copy message** on the hover card would need the `clipboard` capability
  (Medium). **Explain with AI** / **Fix with agent** would need `agents`
  (Medium) and `host::start_agent_task`; they are deliberately left out to
  keep permissions minimal.
- Editor hover actions (API 1.14, `hover-actions` export) could show a lens
  action in the line-edge gutter, e.g. jumping to the first problem on the
  line.

## Build

```sh
openidea-plugin build .            # dist/plugin.wasm (needs the wasm32-wasip2 target)
openidea-plugin check .            # what the IDE validates on install
```

`openidea-plugin` ships with OpenIDEA releases; `cargo install --locked --git
https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin` builds it
from source.

The component is compiled against the released SDK tag in `Cargo.toml`
(`openidea-plugin = { git = "…", tag = "v0.1.61" }`).

## Publish

```sh
openidea-plugin keygen muutot.key                      # once; keep the file secret
openidea-plugin pack . --key muutot.key --publisher muutot
```

Attach `muutot.inspection-lens-<version>.oiplugin` to a release here, then add
the version, URL and SHA-256 to the registry
([l0ng-ai/openidea-plugins](https://github.com/l0ng-ai/openidea-plugins)).
