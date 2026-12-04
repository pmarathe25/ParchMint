# Assistant API

Provider-neutral requests, responses, evidence, errors, and explicitly
authorized tools for the project assistant. This crate performs no project
mutations or network I/O. Credentials have redacted debug output. A caller
includes notes for documents read by the assistant and must revalidate any requested
action before applying it. Ask is read only; Research writes stay within Research.
Source IDs are local to one request.

`default_system_prompt(mode)` returns the complete shipped Ask or Research prompt
shown in Settings; legacy Check uses the Ask default. User overrides are bounded
by `MAX_SYSTEM_PROMPT_BYTES` (32 KiB). Prompt guidance never grants application
permissions: tool allowlists and action validation remain local contracts.
