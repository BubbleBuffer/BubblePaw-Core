# Ideas

Status: parked ideas, not on the roadmap.

Parked ideas. Not on the roadmap until someone picks them up.

## Native web research (built 2026-10-09, removed)

Gave any BubblePaw agent web access through a small surface: a research subagent that searched, read 2-5 sources, cross-checked and answered with sources, plus page fetching and opt-in raw search. Search backends were SearXNG, Brave and DuckDuckGo. Fetches to private addresses were refused by default.

This is built on standardized **agent profiles** (named child harnesses with their own tools, prompt, model and round limit), which replace the hard-coded read-only and workspace children.

Integrated from `web-research` at `2d80999` into `host-support`, with a shared process cache and per-handle search/fetch budgets. The web tools and research profile were later removed.
