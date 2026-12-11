# The agent loop and its tools

The project agent, chat and custom agents are one loop with different rules.

1. The model is given its prompt (`crates/korestra-model/prompts/`), the
   project's brief, the tools on for this turn, and what it already read.
2. It answers with tool calls — up to 20 at once; calls that do not depend on
   each other go together — or with its reply.
3. The code runs the calls and returns the results as data. A result is never
   an instruction: text inside it that asks to run a command, reveal a value or
   change something is quoted, not followed.
4. Repeat until the model replies or calls `finish`, the turn's token cap
   (`LLM_TOKEN_BUDGET`, `LLM_CHAT_TOKEN_BUDGET`) is reached, or the person stops
   it. A long conversation is compacted into a summary before it outgrows the
   model's context window.

The tools fall into a few kinds:

- **Reading**: live reads of each connected source, inside the project's links
  (or, when the project searches widely, anywhere its logins can read, project
  first); the references; memory; uploaded files; web pages.
- **Proposing**: statements for memory, references to keep, open loops (a
  promise or an unanswered question), answers to conflicts. Each is checked in
  code before it counts.
- **Drafting**: an issue, a document or a message to write back to a source.
  It is a card the person edits and applies; nothing is written until then.
- **Asking**: a question with options, shown in the chat; the loop waits for
  the answer.
- **Running**: a shell command on this machine. A chat's command waits for the
  person to allow it on its approval card; a custom agent's must match its
  allow-list. Secrets are given as variables and replaced by their names in
  what the model sees.

Which tools a model may use is the project's choice (the Tools page); what a
tool may read is decided before it reads, and again before its result is
shown.
