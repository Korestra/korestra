# Prompt caching

An agent turn sends the same long beginning many times: the rules, the tools,
the project's brief, and the conversation so far. Providers that cache a
prompt's beginning charge far less for it and answer sooner, so Korestra builds
every request so that the part that does not change comes first and stays the
same from one call to the next.

- The rules and the tool list come first, in a fixed order; what changes
  (the person's question, the newest tool results) comes last.
- Within a turn, earlier tool results stay where they are; new ones are added
  after them.
- Where a provider needs to be told what to cache, the gateway marks it:
  `cache_control` for Claude models on Chat Completions, `cachePoint` blocks on
  Bedrock, cache keys or breakpoints for GPT models. Other providers cache on
  their own.

A cache write lasts an hour by default where the model offers a choice
(`LLM_CACHE_TTL=1h`); `5m` writes cost less but expire sooner, which suits a
project whose agent runs rarely. The Usage page shows what each run and chat
cost, priced from the model's prices.
