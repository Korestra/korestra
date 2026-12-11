# Recognizing Korestra's own words

What Korestra writes — a chat reply, a custom agent's answer, a file, a drafted
message, the memory document — is often copied into Slack, a page, an issue or
a repository, and then read back as a source. If it counted as a source, Korestra
would confirm itself.

So every writing is fingerprinted, and no text is kept: for each run of 6 words
the model composed (after the words it was given are taken out), the first 8
bytes of its SHA-256. When a source is read, a passage is Korestra's own words
when an unbroken run of matching fingerprints covers it and it is at least 8
words long.

- A person who changes a word breaks every fingerprint over it, so what they
  edited is theirs.
- A passage Korestra had already stored from the same item before it wrote is
  the source's: Korestra repeated it, not the other way round.
- Only the matching passages are marked. The rest of the item counts as usual.

The models are told which passages of what they read are Korestra's own words.
Such a passage is not an independent source: a statement whose quotes fall in
one is never published automatically, it cannot settle a conflict, and a
conflict that rests on one is for a person to decide.
