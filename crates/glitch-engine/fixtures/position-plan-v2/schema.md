# Position plan V2

A plan declares reusable strategy groups. Each group owns an ordered list of
legs. Group keys are unique within the strategy and leg keys within the group.
History and risk belong to the runtime group instance and leg key, even when
another group uses the same instrument. A runner must pin a strategy revision
and executable plan hash to each instance. Revision IDs, instance IDs, account
aliases, capital, orders and fills live outside this document.

A subscription key names an instrument and event stream. A group's trigger
references a subscription and can observe an instrument the group never trades.
The instrument identity is the case-sensitive tuple of venue, network, product,
native ID, expiry (for futures) or condition and outcome token (for binaries).
Quote and settlement units and multiplier are contract terms. A catalog must
verify identity and terms before any execution.

Legs declare their opening intent and positive allocation in integer basis
points of group reporting capital, measured as absolute entry notional. The
group specifies its valuation currency. Unallocated capital stays idle. A
valuation or allocation does not reserve collateral or check venue balances.
The only execution policy in V2 is sequential paper execution. Array order is
executable order. Presentation can sort a copy or select keys without rewriting
those arrays.

Group actions are separate from the plan hash. Open applies the plan's entry
targets. Cash purchase, open long and open short are distinct entry intents.
Reduce takes a positive fraction of confirmed open quantity in basis points
and must never reverse it. Closing a cash leg sells held inventory. Closing a
short buys to cover. Close-leg leaves proceeds idle. Close-group targets all
remaining legs. Rebalance supplies a full replacement vector of absolute
allocation weights for that group, including explicit zeroes for legs to close.
A missing target rejects the action. Direction stays the declared opening
intent. Runtime validation of balances, incumbent positions, prices, costs,
lots and partial fills belongs to downstream work.

## Wire and compatibility

Use UTF-8 JSON with unique member names. Wire fields and enum tags are closed.
Unknown versions and unknown members require an explicit compatibility release.
Legacy formats keep their original readers and hashes. Migration must explicitly
produce V2 and preserve the original source and revision. V2 has no fallback to
a legacy reader and does not change any runner default.

Object members use JCS order and compact encoding. Arrays retain wire order.
Optional display names accept omission or null and serialize as omitted in
either case. The executable hash is lowercase SHA-256 of JCS bytes with every
display name omitted. All other fields contribute to the hash. Identifiers are
case-sensitive ASCII strings of 1–128 bytes using letters, digits and
`_-.:/`. Display names have 1–128 UTF-8 bytes and cannot be blank.

Multipliers are positive exact decimal strings with 1–38 integral digits and
up to 18 fractional digits. Accept leading integral zeroes and trailing
fractional zeroes, then remove them, keeping one integral digit and removing an
empty decimal point. Signs, exponent notation, whitespace and JSON numbers
are invalid. Allocation values are integer basis points and sum to at most
10,000 per group. Expiry is a positive Unix timestamp in milliseconds within
the exact JSON integer range.

Plans accept at most 64 KiB of input JSON, 8 groups, 8 legs per group and
32 subscriptions. The wire cap bounds whitespace and JSON escaping separately
from collection sizes. The compact reference basket uses 1,549 bytes. Expanding the single-leg fixture
to 64 legs and 32 subscriptions uses 25,244 bytes. Longer identifiers and UTF-8
labels fit within the remaining budget subject to the wire cap.

## Corpus

`corpus.json` is a language-neutral test input for Rust, Python and TypeScript.
Valid cases carry a plan, expected canonical UTF-8 JSON, executable hash and
byte length of the compact canonical form. Invalid cases apply JSON Pointer
replacements to the named valid case and expect the named field in the
diagnostic. Apply the replacement before serialization. The Rust suite also
exercises action validation, duplicate raw JSON members and resource
boundaries. Consumers can use the corpus without a venue connection.
