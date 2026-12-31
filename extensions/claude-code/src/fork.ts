// Summary forks: a side call that resumes a copy of the mirrored Claude Code
// session, cut after a given BubblePaw message, with one extra user message
// (docs/providers.md, "Summary forks"). The parent's prompt cache is reused
// because the fork keeps its system prompt, tools and options, and its
// conversation is a prefix of the parent's.
//
// The mirror and the parent's session file are only read. The SDK's
// `resumeSessionAt` + `forkSession` cut the copy at a record uuid and
// `persistSession: false` keeps the fork's own file from being written, so a
// fork leaves nothing behind. The cut is found by aligning the session file's
// records with the request's messages (`forkCut`). Tool results (and what rides
// with them) that Claude Code has not been given yet are in no file; they go in
// the fork's own user message (`forkPrompt`). The file is only appended to: where
// it ends early or in a reply still being written the fork fails `transient`, and
// where an earlier record disagrees it is reported `forkImpossible`.

import { getSessionPath } from "cc-session-io";
import { readFileSync } from "node:fs";
import { bubblepawToolName, sanitizeToolId, systemAsUserText } from "./convert.js";
import { isEphemeral, type Mirror } from "./mirror.js";
import { userMessage } from "./prompt-stream.js";
import { ProviderError, type Message, type ModelRequest } from "./types.js";

/** What the fork resumes from: the stable messages up to the cut, and the one
 *  user message (the summary request) asked there. */
export function forkParts(request: ModelRequest): { prefix: Message[]; prompt: string } {
	const last = request.messages.at(-1);
	if (last?.role !== "user" || !last.content) throw new ProviderError("fatal", "a summary fork request must end in one user message");
	const prefix = request.messages.slice(0, -1).filter((m) => !isEphemeral(m));
	if (prefix.length === 0) throw new ProviderError("fatal", "a summary fork needs a conversation to branch");
	return { prefix, prompt: last.content };
}

/** Options that make the query a fork which cannot run a tool: the SDK's
 *  `canUseTool` refuses every call (the host executes tools, never this process,
 *  so a refused call is also never parked for release). Measured: neither the
 *  permission mode nor `canUseTool` changes the cached prefix. The refusal goes
 *  back to the model, and `maxTurns` leaves it exactly one more turn to answer. */
export function forkOptions(parentId: string, cutUuid: string) {
	return {
		resume: parentId,
		forkSession: true,
		resumeSessionAt: cutUuid,
		persistSession: false,
		permissionMode: "default",
		maxTurns: 2,
		canUseTool: async () => ({ behavior: "deny" as const, message: "No tools in this task; answer in text." }),
	};
}

/** What a fork fails with when calling a tool is all it did with its turns. */
export function calledTool(): ProviderError {
	return new ProviderError("fatal", "the summary fork called a tool; none was run");
}

/** The parent session file's records, without a trailing line still being written. */
export function readRecords(mirror: Mirror, claudeDir?: string): any[] {
	let text: string;
	try {
		text = readFileSync(getSessionPath(mirror.ccSessionId, mirror.cwd, claudeDir), "utf8");
	} catch {
		throw unavailable("the session file cannot be read");
	}
	const records: any[] = [];
	for (const line of text.split("\n")) {
		if (!line.trim()) continue;
		try {
			records.push(JSON.parse(line));
		} catch {}
	}
	return records;
}

/** The fork's one user message: what the session file does not hold yet, then
 *  the summary request. A string where there is nothing to carry, else a prompt
 *  stream of that one message (tool results need content blocks; the SDK keeps
 *  the CLI's input open until the run ends). */
export function forkPrompt(pending: readonly Message[], prompt: string) {
	if (pending.length === 0) return prompt;
	const cache = new Map<string, string>();
	const held = pending.map((m) =>
		m.role === "tool"
			? { type: "tool_result" as const, tool_use_id: sanitizeToolId(m.tool_call_id ?? "", cache), content: m.content ?? "", is_error: Boolean(m.is_error) }
			: { type: "text" as const, text: m.role === "system" ? systemAsUserText(m.content) : m.content || "[empty]" },
	);
	const content = [...held, { type: "text" as const, text: prompt }];
	return (async function* () {
		yield userMessage(content);
	})();
}

/** A cut this session file can never be forked at, as opposed to one not written yet. */
function impossible(reason: string): ProviderError {
	const error = new ProviderError("fatal", `no fork cut possible: ${reason}`);
	error.forkImpossible = true;
	return error;
}

function unavailable(reason: string): ProviderError {
	return new ProviderError("transient", `no consistent fork cut: ${reason}`);
}

/** The session file's conversation in message terms: an assistant message
 *  (its records share one API message id; `text` says one carried text), one
 *  tool result, or one block of user text (`note`: a runtime note, which rides
 *  along with a turn and is no BubblePaw message). `rec` is its record. A
 *  steered message is an attachment record (`queued_command`), not a user one.
 *  The placeholder reply Claude Code writes itself when it resumes a session
 *  that ends without one (model `<synthetic>`) is left out, and so is a call to
 *  a tool we do not serve: Claude Code answers it itself inside the same step,
 *  so the records around it are one message (`open`). */
type Item =
	| { k: "a"; uuid: string; mid: string; ids: string[]; text: boolean; rec: number; open: boolean }
	| { k: "t"; uuid: string; id: string; rec: number }
	| { k: "u"; uuid: string; rec: number; note: boolean; text: string };

function items(records: readonly any[], served: ReadonlySet<string>): Item[] {
	const out: Item[] = [];
	const rejected = new Set<string>();
	records.forEach((r, rec) => {
		const steered = r?.type === "attachment" && r.attachment?.type === "queued_command";
		if ((!steered && r?.type !== "user" && r?.type !== "assistant") || r.isSidechain || r.isMeta || !r.uuid || r.message?.model === "<synthetic>") return;
		const content = steered ? r.attachment.prompt : r.message?.content;
		const blocks: any[] = Array.isArray(content) ? content : typeof content === "string" ? [{ type: "text", text: content }] : [];
		if (r.type === "assistant") {
			const calls = blocks.filter((b) => b.type === "tool_use");
			for (const b of calls) if (!bubblepawToolName(b.name, served)) rejected.add(b.id);
			const ids = calls.filter((b) => !rejected.has(b.id)).map((b) => b.id as string);
			const text = blocks.some((b) => b.type === "text" && b.text);
			const prev = out.at(-1);
			if (prev?.k === "a" && (prev.open || (r.message?.id && prev.mid === r.message.id))) {
				prev.uuid = r.uuid;
				prev.mid = r.message?.id ?? "";
				prev.ids.push(...ids);
				prev.text ||= text;
				prev.rec = rec;
				prev.open = false;
			} else out.push({ k: "a", uuid: r.uuid, mid: r.message?.id ?? "", ids, text, rec, open: false });
			return;
		}
		for (const b of blocks) {
			if (b.type === "tool_result" && rejected.has(b.tool_use_id)) {
				// The cut of the message before it takes the refusal along.
				const prev = out.at(-1);
				if (prev) {
					prev.uuid = r.uuid;
					prev.rec = rec;
					if (prev.k === "a") prev.open = true;
				}
			} else if (b.type === "tool_result") out.push({ k: "t", uuid: r.uuid, id: b.tool_use_id, rec });
			else {
				const text = typeof b.text === "string" ? b.text : "";
				out.push({ k: "u", uuid: r.uuid, rec, note: text.startsWith("<system-note>"), text });
			}
		}
	});
	return out;
}

/** Where to cut the session file for `prefix`: the uuid of the record that ends
 *  what the file holds of it, and the messages after that which it does not hold
 *  yet (only tool results and user turns, at the very end of the file). An error
 *  when the file holds a different conversation. Tool-use ids and the order of
 *  assistant messages, tool results and user turns are compared; a run of user
 *  and system messages is one turn however it was written. A cut at a user
 *  message needs a record of the run that ends with its text; without one, or
 *  inside a record (results and a steering text in one record), it is refused.
 *  `served` names the tools of the request. */
export function forkCut(records: readonly any[], prefix: readonly Message[], served: ReadonlySet<string>): { at: string; pending: Message[] } {
	const list = items(records, served);
	const cache = new Map<string, string>();
	let j = 0;
	let last: Item | undefined;
	let calls: string[] = [];
	let pending: Message[] = [];
	const skipNotes = () => {
		while (list[j]?.k === "u" && (list[j] as { note: boolean }).note) j++;
	};
	// Appending never changes a record before the last one.
	const mismatch = (reason: string, settled: boolean) => (settled ? impossible(reason) : unavailable(reason));
	/** The rest of the prefix, when the file ends here and it can all be handed over. */
	const unsent = (p: number) => {
		const rest = prefix.slice(p);
		const fits = rest.every((m) => m.role !== "assistant" && (m.role !== "tool" || calls.includes(sanitizeToolId(m.tool_call_id ?? "", cache))));
		return j >= list.length && last && fits ? rest : undefined;
	};
	for (let p = 0; p < prefix.length; p++) {
		const m = prefix[p];
		if (m.role === "user" || m.role === "system") {
			const rest = unsent(p);
			if (rest) {
				pending = rest;
				break;
			}
			if (list[j]?.k !== "u") throw mismatch("a user turn is missing from the session file", j < list.length);
			const start = j;
			while (list[j]?.k === "u") last = list[j++];
			while (prefix[p + 1]?.role === "user" || prefix[p + 1]?.role === "system") p++;
			if (p === prefix.length - 1) {
				const text = prefix[p].content.trim();
				const at = list.slice(start, j).findLastIndex((i) => i.k === "u" && !!text && i.text.trimEnd().endsWith(text));
				if (at < 0) throw impossible("the cut is at a user message the session file does not show");
				j = start + at;
				last = list[j++];
			}
		} else if (m.role === "assistant") {
			if (!m.content && !(m.tool_calls ?? []).length) continue;
			skipNotes();
			const item = list[j];
			const ids = (m.tool_calls ?? []).map((c) => sanitizeToolId(c.id, cache));
			if (item?.k !== "a" || ids.length !== item.ids.length || ids.some((id) => !item.ids.includes(id))) {
				throw mismatch("an assistant message does not match the session file", j < list.length - 1 || (!!item && item.k !== "a"));
			}
			if (m.content && !item.text) throw mismatch("an assistant message is not fully written yet", j < list.length - 1);
			calls = ids;
			last = item;
			j++;
		} else {
			skipNotes();
			const rest = unsent(p);
			if (rest) {
				pending = rest;
				break;
			}
			const item = list[j];
			if (item?.k !== "t" || item.id !== sanitizeToolId(m.tool_call_id ?? "", cache)) throw mismatch("a tool result does not match the session file", j < list.length);
			last = item;
			j++;
		}
	}
	if (!last) throw unavailable("the session file holds no conversation");
	const next = list[j];
	if (next?.rec === last.rec && !(next.k === "u" && next.note)) throw impossible("the cut falls inside a record");
	return { at: last.uuid, pending };
}
