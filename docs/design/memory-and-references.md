# Memory and references

Korestra keeps two different things, because a project asks two different kinds
of question.

**Memory** is the project's final understanding: what the project is and is
not, its decisions and why, its requirements, plans and procedures — each a
statement with quotes, published only after its checks. It answers *what*,
*how* and *why*. The memory document is written from the published statements;
every line that states something cites the statements it rests on, and a line
that cites nothing is dropped.

**References** are the record: every item collected — a message, an issue, a
page, a commit — and every update to it, with who said, did or changed what,
and when. They answer *who*, *when* and *what changed*, and chat searches them
when memory has no answer. The project agent decides which items are worth
keeping as references and keeps them whole, not just the part it read.

Activity belongs in the references, not in memory: "Alex moved the ticket to
Done on Tuesday" is a reference; "releases need two approvals" is memory.

Both are built from the ledger. The memory document and the reference index are
rebuilt from it at any time (`korestra memory`, `korestra references index`), and
a backup carries the ledger and the evidence, not the derived views.
