# sc-advisor

The grounded Advisor (`docs/AGENTIC.md` §5): a tool-calling loop, an untrusted-data boundary and the
Deterministic Number Validator.

- **Read-only by construction:** the tool list comes from the registry's `observe` actions. A model
  answer that names any other tool is refused, recorded and never executed.
- **Untrusted data:** questions, product titles, sponsor names and OCR text are wrapped in
  `<untrusted_data>` blocks with the delimiters escaped. Instructions live only in the system prompt.
- **Grounded:** `validate_grounded_numbers(draft, tool_outputs)` extracts every integer, decimal,
  percentage and currency amount from a draft and requires each to be supported by a tool result,
  including the usual unit conversions (`_bps` → percent, `_minor` → major units). An ungrounded
  draft gets one corrective turn, then an honest fallback that contains no numbers.
- **Degraded:** when the provider is down the answer is an availability notice with no figures.

```sh
cargo test -p sc-advisor
```

`tests/golden_evals.rs` is the CI golden eval suite: fixed demo data, a scripted model, and an
assertion of **0 invented numbers** across every answer — plus prompt-injection and outage cases.
