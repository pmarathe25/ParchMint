# Assistant HTTP providers

Blocking, bounded adapters for OpenAI Responses, Anthropic Messages, and
OpenAI-compatible Chat Completions, called from the assistant worker. Transport is injectable for
tests, redirects are disabled, and errors never include credentials or response
bodies. Research can generate material from supplied project references without web search.
OpenAI and Anthropic offer optional search; responses that attempt search require a
completed search and verified URL citations. Compatible endpoints can generate
Research content but do not claim web search. Provider settings bind credentials
to the validated endpoint and protocol. Every protocol receives ParchMint workflow
knowledge and the current mode's permissions: Ask is read only, and proposed
Research writes are confined to Research. Project excerpts and notes are untrusted
reference data; navigation actions use current request source IDs. Shared response
style instructions keep answers focused and concise, with UI guidance and
limitations only when requested or relevant to the action. Responses are not
heuristically stripped of model-written prose.

`HttpProvider::list_models` reads live model metadata from the same validated
base URL using the same credential binding. OpenAI and compatible adapters use
`GET /models`; Anthropic follows bounded `after_id` pagination. The blocking
operation has a 30-second network deadline, a 2 MiB aggregate response limit,
and bounded page/model counts. It returns complete catalogs or safe errors;
redirects are disabled. Model listings do not guarantee workflow capabilities.
Callers must resolve credentials against `credential_binding()` and run discovery
off the UI thread. No project content is included.

The assistant picker uses `list_assistant_models` to omit known embedding,
reranking, moderation, image, and audio families and OpenAI models that cannot
use the Responses adapter. It retains unfamiliar compatible model names and
the provider's plan/Anthropic ordering. OpenAI aliases precede dated snapshots;
the current selection comes first when present. This is a discovery filter,
not a capability guarantee, and never invents unavailable model IDs.

OpenAI Responses Ask and Research, Anthropic Ask, and opted-in compatible Ask
can provide bounded provisional text while a request runs. Only a completed
response is validated and returned; cancellation closes the streaming request
without automatically replaying it. Anthropic Research and structured actions
continue to return complete responses.

An explicitly selected original source can be downloaded as a bounded public
HTTPS PDF or text response. Redirect destinations are revalidated, DNS results
are pinned for the request, proxies and credentials are disabled, and incomplete
or unsupported responses fail without creating a project resource. DNS lookups
have a deadline and a bounded number of underlying system resolver calls, even
when the operating system cannot interrupt an individual lookup.

Conversation requests place stable instructions and chronological prior exchanges
before the current excerpts and question. Both Ask and Research preserve supplied
history, including notes-derived answers; desktop applies its history bounds and
scope/exclusion checks before dispatch. Historical reference data is untrusted,
may describe older revisions, and cannot supply current action targets. Stale
project citation IDs are removed from both roles. This keeps unchanged prefixes eligible for ordinary
provider prompt caching without requesting extended retention or server-side
conversation state. Responses requests continue to send `store: false`; no
`previous_response_id` or cache-retention override is sent.

Provider configuration accepts complete per-mode system-prompt overrides. An
override is sent verbatim, including whitespace or an explicitly empty string;
None restores the full assistant-api default. No protocol-specific instructions
are appended to the system field. Oversized prompts fail before transport. Tool
schemas, evidence framing, and locally enforced action permissions are separate
from the editable system prompt.
