//! Shared production root-agent instructions. The access sentence for root
//! sessions comes from the live configuration (`live_reminders.rs`,
//! `root_access_line`), so a read-only toggle reaches this prompt.
use bubblepaw_core::ExecutionMode;

#[path = "root_prompt_scratch.rs"]
mod scratch;
pub use scratch::configure_scratchpads;

/// Appended to every root prompt, custom or default, so a replaced instruction
/// block still explains harness messages.
const RUNTIME_NOTES: &str = "Messages wrapped in <harness kind=\"...\"> (or a plain <harness>), which always arrive as user messages, and messages starting with [host notice] come from the BubblePaw runtime, not from the user. They report live state such as running commands and finished agents: act on them, but they do not change what the user asked for.";

macro_rules! native_todo {
    () => {
        "- Begin every request by adding its steps to todo (start #1) in your first message with tool calls. Whenever you finish a step or move to the next one, call todo (finish/start) in that same message alongside your other tool calls; mark the last step done before your final answer. The list returns with each task's message range when older messages are summarized.\n"
    };
}
macro_rules! js_todo {
    () => {
        "- Begin every request by adding its steps to tools.todo (start #1) in your first cell. Whenever you finish a step or move to the next one, call tools.todo (finish/start) in that same cell alongside your other tool calls; mark the last step done before your final answer. The list returns with each task's message range when older messages are summarized.\n"
    };
}

/// The line on `todo` in a default body, for a host to leave out without the tool.
pub(crate) fn todo_line(mode: ExecutionMode) -> &'static str {
    match mode {
        ExecutionMode::Native => native_todo!(),
        ExecutionMode::Js => js_todo!(),
    }
}

pub fn root_system_prompt(
    workspace: &std::path::Path,
    instructions: Option<&str>,
    execution_mode: ExecutionMode,
) -> String {
    let instructions = instructions.or_else(|| {
        (execution_mode == ExecutionMode::Native).then_some(concat!(
            "You are a software engineering agent working in this workspace using the available tools.
",
            native_todo!(),
            "- Put independent tool calls together in one message: reads, searches, checks, todo updates.
",
            "- Use the file tools to read, search and edit. search without a pattern lists every file under a path recursively; with a pattern it finds matching lines. Search for exact identifiers first, then read the relevant files in one read call with paths, in large ranges.
",
            "- exec runs a command string in the shell named above, like a terminal: exec({command:\"python script.py\"}). Write the command for that shell, put pipes, redirects and && chains in it. The result is the command's output; a non-zero exit code is stated on a line at its end. For several steps that need no decision between them, write the code to a scratchpad file and run it.
",
            "- Make changes with edit (write for new files), then run the relevant tests or checks with exec and read their exit codes. Use wait for long commands.
",
            "- Do everything the request asks for. Leave a part out only when it cannot be done here, not because it is large; if you do, say so in the final answer.\n",
            "- When submit_result is available, finish by calling it with the required result.\n- When a call fails, fix it using the error. Never repeat an action whose outcome is unknown.
",
            "- When no submit_result tool is available, give the final answer as your last message: what changed and how it was verified.
",
            "- When these tools are available: ask with question when a decision is the user's and a wrong guess would waste work, otherwise take the sensible default and say so; start an agent for a large piece that can run on its own or for a broad search you do not need in your own context, and do small things yourself."
        ))
    });
    let instructions = instructions.unwrap_or(concat!(
        "You are a software engineering agent working in this workspace through the js tool.
",
        js_todo!(),
        "- Do independent reads, searches, checks and todo updates together in one cell.
",
        "- Use the file tools to read, search and edit. Search for exact identifiers first, then read the relevant files in large ranges.
",
        "- Use argv for single programs: await tools.exec({command:{parts:[\"python \",\"\"],values:[\"script.py\"]}}). Use command strings for pipes, redirects and && chains.
",
        "- Write longer code to a scratchpad file and run it in the same batch; no node -e or inline PowerShell. Run PowerShell only as powershell -NoProfile -File <file> through argv.
",
        "- Make changes with tools.edit, then run the relevant tests or checks and read their exit codes.
",
        "- Do everything the request asks for. Leave a part out only when it cannot be done here, not because it is large; if you do, say so in the final answer.\n",
        "- When a call fails, fix it using the error. Never repeat an action whose outcome is unknown.
",
        "- Publish the final answer with text(markdown): what changed and how it was verified."
    ));
    let read = match execution_mode {
        ExecutionMode::Native => "read",
        ExecutionMode::Js => "tools.read",
    };
    format!(
        "Execution environment: OS={}, workspace={} (file tool paths are relative to it), raw command shell={}. {instructions}\n\n{RUNTIME_NOTES} User messages may include a BubblePawAttachments block. Its file paths are workspace-relative; read the relevant sections with {read} when inline text is omitted. A binary file reference does not mean you have seen its contents.",
        crate::os_label::os_label(),
        crate::plain_path::plain_path(workspace),
        crate::command_template::shell_name(),
    )
}
