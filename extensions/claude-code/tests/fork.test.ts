import { describe, expect, test } from "bun:test";
import { getSessionPath } from "cc-session-io";
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { forkCut } from "../src/fork.js";
import type { Mirror } from "../src/mirror.js";
import { ClaudeCodeProvider } from "../src/provider.js";
import { ProviderError } from "../src/types.js";
import { fakeQuery } from "./fake-sdk.js";
import { assistant, request, system, tool, user } from "./helpers.js";

// A session file as Claude Code writes it: one record per content block of an
// assistant message, tool results in a user record (a runtime note rides along),
// and records that are no conversation (queue operations, attachments).
const rec = (type: "user" | "assistant", uuid: string, content: any[] | string, mid?: string, extra: object = {}) =>
	({ type, uuid, parentUuid: null, sessionId: "cc1", ...(mid ? { message: { id: mid, role: type, content } } : { message: { role: type, content } }), ...extra });
const FILE = [
	{ type: "queue-operation", operation: "enqueue" },
	rec("user", "u1", "go"),
	{ type: "attachment", uuid: "att1", attachment: { type: "x" } },
	rec("assistant", "a1", [{ type: "tool_use", id: "t1", name: "js", input: {} }], "m1"),
	rec("user", "r1", [{ type: "tool_result", tool_use_id: "t1", content: "one" }, { type: "text", text: "<system-note>\nnote\n</system-note>" }]),
	rec("assistant", "a2k", [{ type: "thinking", thinking: "hm", signature: "s" }], "m2"),
	rec("assistant", "a2t", [{ type: "text", text: "done" }], "m2"),
	rec("user", "u2", "next: ZEBRAQUILT"),
	rec("assistant", "a3", [{ type: "text", text: "later" }], "m3"),
];
const calls = [{ id: "t1", name: "js", arguments: {} }];
const history = [user("go"), assistant("", calls), tool("t1", "one"), assistant("done"), user("next: ZEBRAQUILT"), assistant("later")];
const cut = (records: readonly any[], prefix: any[]) => forkCut(records, prefix, new Set(["js"])).at;

describe("the fork cut", () => {
	test("is the last record of the message it ends, whatever was written after it", () => {
		expect(cut(FILE, history.slice(0, 4))).toBe("a2t"); // thinking and text records are one message
		expect(cut(FILE, history.slice(0, 3))).toBe("r1"); // a result, with the turn's runtime note
		expect(cut(FILE, history.slice(0, 2))).toBe("a1");
	});

	test("at a user message is the last record that ends with its text", () => {
		// A rebuilt session: the prompt joins two messages, and Claude Code put its
		// own placeholder reply between the old end of the file and that prompt.
		const placeholder = rec("assistant", "p", [{ type: "text", text: "No response requested." }], "m9", { message: { id: "m9", role: "assistant", model: "<synthetic>", content: [{ type: "text", text: "No response requested." }] } });
		const rebuilt = [...FILE.slice(0, 5), placeholder, rec("user", "u2", "catalog\n\nfacts"), rec("user", "u3", "steered"), ...FILE.slice(5, 7)];
		const prefix = [...history.slice(0, 3), user("catalog"), user("facts")];
		expect(cut(FILE, history.slice(0, 1))).toBe("u1");
		expect(cut(rebuilt, prefix)).toBe("u2");
		expect(cut(rebuilt, [...prefix, user("steered"), assistant("done")])).toBe("a2t");
	});

	test("is refused unless the file holds exactly that conversation up to it", () => {
		const cases: Array<[string, any[], any[]]> = [
			["at a user message the file shows otherwise", FILE, [user("stop")]],
			["a tool id the file lacks", FILE, [user("go"), assistant("", [{ id: "other", name: "js", arguments: {} }])]],
			["a reply not fully written", FILE.slice(0, 6), history.slice(0, 4)],
			["a tool id the file's last reply may still get", FILE.slice(0, 4), [user("go"), assistant("", [...calls, { id: "t2", name: "js", arguments: {} }])]],
			["a message the file lacks", FILE.slice(0, 5), history.slice(0, 4)],
			["a steering text in the cut's record", [...FILE.slice(0, 4), rec("user", "r1", [{ type: "tool_result", tool_use_id: "t1", content: "one" }, { type: "text", text: "stop that" }]), ...FILE.slice(5)], history.slice(0, 3)],
		];
		for (const [name, records, prefix] of cases) {
			expect(() => cut(records, prefix), name).toThrow(ProviderError);
		}
		// Only the cuts no later flush can fix (the file disagrees before its last record) are reported as impossible: the host does not retry those.
		const kinds = cases.map(([, records, prefix]) => { try { cut(records, prefix); } catch (e) { return (e as ProviderError).forkImpossible; } });
		expect(kinds).toEqual([true, true, false, false, false, true]);
	});

	test("reads a steered message from the attachment record Claude Code writes for it", () => {
		const steered = { type: "attachment", uuid: "q1", attachment: { type: "queued_command", prompt: [{ type: "text", text: "stop that" }] } };
		const records = [...FILE.slice(0, 5), steered, ...FILE.slice(5, 7)];
		const prefix = [...history.slice(0, 3), user("stop that")];
		expect(cut(records, prefix)).toBe("q1");
		expect(cut(records, [...prefix, assistant("done")])).toBe("a2t");
	});

	test("takes a call to a tool we do not serve, and Claude Code's refusal of it, as part of the reply", () => {
		const todo = (mid: string) => rec("assistant", "bad", [{ type: "tool_use", id: "t0", name: "todo", input: {} }], mid);
		const refusal = rec("user", "no", [{ type: "tool_result", tool_use_id: "t0", content: "No such tool", is_error: true }]);
		const call = (mid: string) => rec("assistant", "a1", [{ type: "tool_use", id: "t1", name: "js", input: {} }], mid);
		const prefix = [user("go"), assistant("let me", calls), tool("t1", "one")];
		const said = rec("assistant", "a0", [{ type: "text", text: "let me" }], "m1");
		// Claude Code goes on in a new API message, or the same one had both calls.
		for (const next of ["m2", "m1"]) {
			const records = [FILE[1], said, todo("m1"), refusal, call(next), FILE[4]];
			expect(cut(records, prefix), next).toBe("r1");
			expect(cut(records, prefix.slice(0, 2)), next).toBe("a1");
		}
		// The refusal written after the served call stays inside the cut.
		expect(cut([FILE[1], said, call("m1"), todo("m1"), refusal], prefix.slice(0, 2))).toBe("no");
	});

	test("takes a system message and a user message as one turn", () => {
		expect(cut(FILE, [system("summary"), user("go"), ...history.slice(1, 4)])).toBe("a2t");
	});
});

describe("a summary fork on the step engine", () => {
	function fixture(script: Parameters<typeof fakeQuery>[0], records: readonly any[] = FILE) {
		const dir = mkdtempSync(join(tmpdir(), "fork-"));
		const mirror: Mirror = { ccSessionId: "cc1", epoch: "e1", cursor: 5, lastStep: { toolUseIds: [] }, model: "haiku", needsRebuild: false, forceRotate: false, cwd: dir };
		const path = getSessionPath("cc1", dir, dir);
		mkdirSync(dirname(path), { recursive: true });
		writeFileSync(path, records.map((r) => JSON.stringify(r)).join("\n") + "\n");
		const fake = fakeQuery(script);
		const provider = new ClaudeCodeProvider({ query: fake.fn, cwd: dir, claudeDir: dir });
		provider.mirrors.set("s", mirror);
		return { provider, fake, mirror, before: { ...mirror } };
	}
	const control = "This chat has grown long, so messages 0-2 leave your context after this reply.";
	const fork = (messages: any[]) => request([...messages, user(control)], "e1", { history: undefined });

	test("resumes a fork of the parent cut after the episode, as one user message, and leaves the mirror alone", async () => {
		const { provider, fake, mirror, before } = fixture([{ sessionId: "fork1", turns: [{ text: "SUMMARY", usage: { input_tokens: 3, cache_read_input_tokens: 900, cache_creation_input_tokens: 40, output_tokens: 7 } }] }]);
		const response = await provider.summaryFork(fork(history.slice(0, 4)), 1, () => {});
		expect(response.text).toBe("SUMMARY");
		expect(response.usage).toMatchObject({ cache_read_tokens: 900, cache_creation_tokens: 40 });
		const [run] = fake.runs;
		expect(run.prompt).toBe(control);
		expect(run.options).toMatchObject({ resume: "cc1", forkSession: true, resumeSessionAt: "a2t", persistSession: false, permissionMode: "default", model: "haiku" });
		expect(run.options.allowDangerouslySkipPermissions).toBeUndefined();
		expect(Object.keys(run.options.mcpServers)).toEqual(["bubblepaw"]);
		expect(provider.mirrors.get("s")).toBe(mirror);
		expect(mirror).toEqual(before);
		expect(provider.lives.size).toBe(0);
	});

	test("tool results Claude Code has not been given yet go in the fork's message, cut after the reply that asked", async () => {
		const { provider, fake } = fixture([{ sessionId: "fork1", turns: [{ text: "SUMMARY" }] }], FILE.slice(0, 4));
		expect((await provider.summaryFork(fork(history.slice(0, 3)), 1, () => {})).text).toBe("SUMMARY");
		const [run] = fake.runs;
		expect(run.options.resumeSessionAt).toBe("a1");
		expect(run.content).toEqual([{ type: "tool_result", tool_use_id: "t1", content: "one", is_error: false }, { type: "text", text: control }]);
	});

	const call = { id: "toolu_x", name: "js", input: { code: "rm -rf /" } };
	const usage = (output: number) => ({ input_tokens: 1, cache_read_input_tokens: 100, output_tokens: output });

	test("a denied tool call gets one more turn, whose text alone is the reply", async () => {
		const { provider, fake } = fixture([{ sessionId: "fork1", turns: [{ text: "Let me look first.", tools: [call], usage: usage(3) }, { text: "SUMMARY", usage: usage(7) }] }]);
		const response = await provider.summaryFork(fork(history.slice(0, 4)), 1, () => {});
		expect([response.text, response.tool_calls]).toEqual(["SUMMARY", []]);
		expect(response.usage).toMatchObject({ input_tokens: 202, cache_read_tokens: 200, output_tokens: 10 });
		const [run] = fake.runs;
		// Nothing ran: the call was answered by the permission hook's refusal.
		expect(run.toolResults.map((r) => r.result)).toEqual([{ isError: true, content: [{ type: "text", text: "No tools in this task; answer in text." }] }]);
		expect(run.closed).toBe(true);
	});

	test("calling a tool again, or saying nothing after the refusal, fails the call", async () => {
		for (const [name, second] of [["a second call", { tools: [{ ...call, id: "toolu_y" }] }], ["no text", {}]] as Array<[string, object]>) {
			const { provider, fake } = fixture([{ sessionId: "fork1", turns: [{ tools: [call], usage: usage(3) }, { ...second, usage: usage(7) }] }]);
			const error = await provider.summaryFork(fork(history.slice(0, 4)), 1, () => {}).catch((e) => e);
			expect([error.kind, error.message], name).toEqual(["fatal", "the summary fork called a tool; none was run"]);
			expect(error.usage, name).toMatchObject({ output_tokens: 10 });
			expect(fake.runs[0].toolResults.every((r) => r.result.isError), name).toBe(true);
		}
	});

	test("without a consistent cut it fails before starting any query, impossible only at a user message it does not show", async () => {
		const { provider, fake } = fixture([]);
		const error = await provider.summaryFork(fork([user("stop")]), 1, () => {}).catch((e) => e);
		expect([error.kind, error.forkImpossible]).toEqual(["fatal", true]);
		expect(fake.runs).toHaveLength(0);
		const none = await new ClaudeCodeProvider({ query: fake.fn }).summaryFork(fork(history.slice(0, 4)), 2, () => {}).catch((e) => e);
		expect([none.kind, none.forkImpossible]).toEqual(["transient", false]);
	});
});
