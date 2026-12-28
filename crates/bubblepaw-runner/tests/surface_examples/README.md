# Shared panel examples

Copied unchanged from [bb-ui](https://github.com/BubbleBuffer/bb-ui), the UI kit
that draws the panels: `packages/bb_ui/test/surface_examples/` at commit
`28aa167f`. Don't edit them here; copy the folder again and update the commit.

- `valid/`: the kit draws every part, and the `panel` tool accepts the panel.
- `wrong/`: the kit replaces every node of `children` by its `fallback`, and the
  `panel` tool refuses a panel with any one of them.
