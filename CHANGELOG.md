# Changelog

Notable changes per release. Releases before this file existed are described by
their tags.

## Unreleased (next minor version)

### Added

- The host-less client builds for web browsers (`wasm32-unknown-unknown`), with the
  new crate `bubblepaw-web`. See [docs/sdk.md](docs/sdk.md#in-a-browser).
- Browsers pair as their own kind of device. The host gives a browser `read`
  unless the person making the code chose more for a browser
  (`bubblepaw remote pair --browser`, `RemoteServer::pair_with_grant`). Other
  devices get what they got before. See [docs/remote.md](docs/remote.md#browsers).
- `RemoteError::HostRefusedBrowser`: the host is too old to pair with a browser.

### Changed

- An entry in `clients.json` with a device kind this version does not know is
  refused on its own instead of making the whole file unreadable.

### Going back to an older version

- Revoke paired browsers first. An older version cannot read `clients.json` while
  one is in it: it reports an error and does not start sharing. It does not change
  the file, so the other pairings are still there after updating again or removing
  the browser.
