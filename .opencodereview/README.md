# OCR project rules: test review

`.opencodereview/rule.json` is the project-level rule file that
`open-code-review` (`ocr`) loads by itself. No `--rule` flag is needed, in
`ocr rules check` and in delegation mode (`ocr delegate preview`,
`ocr delegate rule`).

Founder decision: add the test review rule group that the 2026-11-27
review round lacked. Until then test code was reviewed against the generic
language rules.

| File | Role |
|------|------|
| `rules-tests.md` | The review rule group for test code |
| `rule.json` | `include` re-admits test files to the review set; `rules` maps them to `rules-tests.md` |

## Why `include` is needed

Stock `ocr delegate preview` drops test files before rule resolution
(`exclude_reason: default_path`), so a rule mapping alone never reaches
them. The `include` list turns them back into reviewable files. It must
stay in step with `rules`.

## Use

```sh
ocr rules check --color never crates/cli/tests/headless_exec.rs   # Source: Project (.opencodereview/rule.json)
ocr delegate preview --format json
ocr delegate rule --format json <paths...>
```

- A matching entry **replaces** the language's built-in rule. To keep both,
  add `"merge_system_rule": true` to that entry.
- Entries are tried in file order and the first `path` that matches wins.
- `rule` paths are relative to the repository root.
- Do not pass this file with `--rule`: in that mode a relative `rule` path
  is resolved against the JSON file's directory instead, and every entry
  falls back with a warning.
- `**/test_*.rs` is deliberately absent. It would route
  `crates/tool-impls/src/tools/test_runner.rs` (the `run_tests` tool, a
  production file) to the test rules. Test-only helpers are matched by
  `**/test_support.rs` and `**/test_support/**`.

## Known limitations

- **Inline test modules are not routed here.** Path matching cannot see a
  `#[cfg(test)] mod tests` inside a production file, so that file keeps the
  language rule; `build.rs` tests are in the same position. `rules-tests.md`
  asks the reviewer to apply its checklist to test blocks in a diff, but
  nothing enforces that.
- **A missing rule file degrades silently.** Invalid JSON fails loud
  (`Error: load rules: unmarshal project rule`). A `rule` path that does not
  resolve prints one `[ocr] WARNING: rule file not found` line and falls
  back to the built-in rule.
- **The schema is not a published contract.** It was established against
  `ocr` v1.14.4 by local probing (`rules[].path`, `rules[].rule`,
  `rules[].merge_system_rule`, `include`, `exclude`). After upgrading `ocr`,
  re-run `ocr rules check` on a test path and on a production path.

## Where the rules come from

Each section encodes findings from the test reviews T01–T36 of the
2026-11-27 round (274 findings, most of them fixed in a `test(scope)`
commit), plus the testing rules in `AGENTS.md` ("Code, migrations, and
evidence").

| Section in `rules-tests.md` | Findings it encodes |
|-----------------------------|---------------------|
| Cannot Fail for What Its Name Claims | T14-2, T17-7, T28-1; T08-3, T16-2, T11-4, T29-10; T24-1, T34-5, T18-4; T11-2, T16-13, T16-17; T09-6, T17-8 |
| Fixture Cannot Tell the Guard From No Guard | T22-2, T03-1, T29-9, T06-20, T25-4; T22-5, T29-11; T24-8, T28-3, T34-4 |
| Silent Skip | T16-1, T29-1, T35-1, T01-6, T30-9; T21-1, T23-3; T16-10, T16-11; T06-9, T06-10; `crates/cli/build.rs` (T34 follow-up) |
| Damages Real State | T01-11, T33-1, T09-1, T24-5, T34-1, T12-10, T12-11; T12-12, T12-8, T17-6, T34-3; T28-4, T10-6; T06-7, T06-14, T04-7, T17-9 |
| Shared Process State | T30-1, T30-6, T16-15, T14-9, T33-2; T13-2, T12-4, T18-2 |
| Time and Synchronization | T30-4, T32-2; T24-9, T15-7, T09-8; T05-2; T36-2 |
| Wrong Contract, Wrong Cost | T17-3, T27-5, T10-2, T11-4; AGENTS.md; T33-5; T06-8, T24-2, T29-12 |
