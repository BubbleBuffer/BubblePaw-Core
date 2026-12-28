import { describe, expect, test } from "bun:test";
import { createToolServer, ParkingLot } from "../src/mcp-server.js";

// The runner's todo definition (crates/bubblepaw-runner/src/todo.rs). The Rust
// test builtin_tool_schemas checks every built-in schema is an object; this one
// checks the extension serves todo with that shape.
const todo = {
	name: "todo",
	description: "Maintain this chat's task list.",
	input_schema: {
		type: "object",
		properties: {
			reset: { type: "boolean" },
			add: {
				type: "array",
				items: {
					type: "object",
					properties: { text: { type: "string", minLength: 1, maxLength: 400 }, start: { type: "boolean" }, note: { type: "string", maxLength: 400 } },
					required: ["text"],
					additionalProperties: false,
				},
			},
			finish: { type: "array", items: { type: "integer", minimum: 1 } },
		},
		additionalProperties: false,
	},
};

describe("MCP tool schemas", () => {
	test("todo's object schema is served", () => {
		expect(() => createToolServer("bubblepaw", [todo], new ParkingLot())).not.toThrow();
	});

	test("a bare array schema is rejected naming the tool", () => {
		const bare = { ...todo, input_schema: todo.input_schema.properties.add };
		expect(() => createToolServer("bubblepaw", [bare], new ParkingLot())).toThrow(/^todo: MCP tool parameters must be an object schema/);
	});
});
