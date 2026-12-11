# Verified quotes

A statement in project memory is only as good as the words it rests on, so the
words are checked in code, not trusted to the model.

When a model proposes a statement, it gives each quote with the revision it
comes from and the place in that revision: a start and an end, counted in
characters. Before the statement is kept:

- the revision must be one the model was actually given — an invented id is
  refused;
- the place must lie inside that revision's text;
- the text at that place must equal the quote, character for character. A
  paraphrase, a quote with a word changed, or a quote moved to the wrong place
  is refused.

A statement that fails is dropped and the reason is recorded; the rest of the
model's answer still counts. A statement that passes keeps its quotes with
their places, so anyone can open the exact bytes it rests on.

Times get the same care: a calendar date in a statement must be written in one
of its quotes. When the source says "by the end of the month", the statement
keeps those words; a date worked out from them is kept beside it, marked as
worked out.

The check runs in `korestra-model` (the gateway) before a result is returned,
and the evidence bytes it compares with are the ones the connector stored under
their digest.
