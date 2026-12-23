# Panels

Status: built 2026-12-23. Core feature `panel`; host method `panel.act`.

The `panel` tool lets the model show a small interactive panel in a chat from
plain data. A panel is bounded host state, survives restart, and never enters
the prompt. The app reports control use with `panel.act`. An approval is a
different record and method; nothing here reads or settles approvals.

## Host state

Each panel is stored in the chat's authoritative host-state table under
`panel:<id>`. The id matches `[a-z0-9][a-z0-9_-]{0,39}`. An open panel's value
is:

```json
{
  "id": "settings",
  "title": "Settings",
  "surface": {"v": 1, "children": []},
  "run_id": "run-id",
  "shown_at": "2026-12-23T12:00:00Z"
}
```

`shown_at` is RFC 3339 UTC, set when the panel first appears and kept on
updates. A closed panel's value is `null`. Changes publish the existing
`host_state_changed {key, value}` event and its snapshot with key
`panel:<id>`; a chat can have at most 8 open panels.

## The `panel` tool

Input: `{"id": "...", "title": "...", "surface": {...}}`. `surface: null`
closes the panel. The tool is `read_only` with no approval; session-local
presentation has no external effect to replay. It is registered with the
other host support tools, so JavaScript cells reach it as `tools.panel`.

Validation errors say what to fix:

- `id`: `[a-z0-9][a-z0-9_-]{0,39}`.
- `title`: 1 to 80 characters.
- `surface`: an object with `v: 1` and `children`, serialized to at most 48
  KiB, node depth at most 8, at most 500 nodes.
- Every node `type` is one of `section`, `row`, `card`, `list`, `facts`,
  `text`, `notice`, `empty`, `progress`, `chart`, `table`, `checklist`,
  `actions`, `toggle`, `choice`, `field`, `button`, `status`. An unknown
  type error lists them. Other fields belong to the app's SurfaceView schema
  and are not exhaustively checked here.
- Control ids (`toggle`, `choice`, `field`, `button`, `checklist` items
  and `list` items with `tappable: true`) are nonempty and unique in the panel.

## The `panel.act` method

Params: `{"session_id", "panel_id", "control", "value"}`. Minimum profile:
`Edit`. Unknown panels or controls, a disabled control, and a value of the
wrong type are errors.

- `toggle` and checklist items take a boolean `value`; it is saved as the
  node's `value` or `checked`.
- `choice` takes a string that must be one of the node's option `value`s.
- `field` takes a string of at most 4096 bytes.
- `button` takes `null` or its own `value`; a tappable list item takes `null`
  and counts as a button named by its title. Pressing one does not change host state; it delivers
  one user message to the session, steering when a run is active and
  otherwise starting one. Its text is:

  ```text
  Panel "<title>" (<id>): pressed "<button label>" (<control>).
  ```

  When the panel has other value-bearing controls, a second line is
  `Values: <compact JSON from control id to current value>`. Newlines in the
  title and button label become spaces.

Changed control values are saved in the stored surface and publish the
ordinary `host_state_changed` event. `panel.act` returns the saved panel for
a control change and `null` for a button press.
