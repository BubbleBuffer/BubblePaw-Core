# context-view

Turns recorded BubblePaw provider requests into one self-contained HTML file. Open it in a browser and step through a chat: what was in the context at every request, what was added, what a summary replaced, what BubblePaw injected, and what the model did next.

## Record a log folder

Set `BUBBLEPAW_PROVIDER_DUMP_DIR` to a folder before running BubblePaw:

```sh
BUBBLEPAW_PROVIDER_DUMP_DIR=/path/to/log/requests bubblepaw ...
```

BubblePaw writes pairs `<timestamp>-<kind>-<seq>.request.json` and `.response.txt` into that folder. The command accepts either the folder that contains `requests/` or the `requests/` folder itself. Optional files next to `requests/` are used when present:

- `usage.jsonl`: token counts for requests whose response has no usage.
- `NN.jsonl`: BubblePaw events; `context_compaction` events with kind `applied` label the summary step.

## Run

```sh
node tools/context-view/context-view.mjs <log-folder> [-o out.html] [--title "..."]
```

The page contains the whole recorded chat, including file contents and command output, so share it as carefully as the chat itself.

Token counts per part are estimates, fitted to the input tokens the provider reported.

The output defaults to `context-view.html` in the current folder. The page reads `#step=<n>` and `#part=<index>` from the address.

## Tests

```sh
node --test tools/context-view/timeline.test.mjs
```

Plain Node 22 ESM and plain browser HTML/CSS/JS. No dependencies, no build step, no network.
