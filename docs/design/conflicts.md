# Conflicts

Memory changes as the project changes, and two sources can disagree. Korestra
never picks a winner by itself.

When a statement is proposed, it is compared with the related statements memory
already holds. A model labels how each pair relates; the code decides what the
label means:

| Relationship | What happens |
|---|---|
| duplicate, corroboration | the same statement: nothing new is published |
| elaboration, unrelated | no conflict |
| scoped variation | both hold, each in its own scope (an environment, a customer, a release) |
| historical transition, possible supersession, contradiction, intent and implementation drifting apart | a conflict: it waits in the Inbox for a person |

A label the code does not know is treated as a possible supersession, so an odd
answer from a model leads to a person, never to a silent change.

Recency, repetition and the name of a source never decide which statement is
correct. The model's comparison says what is unknown and asks the reviewer one
concrete question; the person answers it: keep the old statement, take the new
one, keep both with their scopes, or write the statement in their own words.
Every decision is recorded with who made it, and the statement that was
replaced stays in the history.

A statement that conflicts with nothing is published when auto-approve is on
(the default without sign-in, off where people sign in) and shown once in the
Inbox; with auto-approve off, every statement waits for review. The project
agent answers the conflicts it can settle from the sources and leaves the rest
to people.
