# JSON output

[Documentation](../README.md) · [CLI reference](README.md)

Commands that list or inspect state accept `--json` and then print one
JSON document on standard output instead of text. Warnings and errors still
go to standard error, and the [exit status](exit-status.md) is the same as
in text mode, so `cps search --json NAME` prints `[]` and exits with 3 when
nothing matches.

| Command | Document |
| --- | --- |
| `list`, `search` | An array of packages: `id`, `name`, `status`, `summary`. `list --frozen` returns an object keyed by package name; `list --intent` returns intent rows (`id`, `name`, `requested`, `profile`); `search --file` returns an array of `{package, path}` |
| `info`, `policy` | One package, or its selection policy across publishers |
| `owner`, `contents`, `deps`, `rdeps` | An array of package IDs or paths |
| `why` | The package's local request, signed profile role, dependents, recommenders, and the dependency path that keeps it installed |
| `verify` | An array of findings, each with `is_error` and `message` |
| `history`, `status` | `history` prints transaction objects (or one object for `PLAN_SHA256`) with `operation` and `details`. `status` prints revision and pending transaction (plus `running`, `next_boot`, `next_boot_auto_staged`, `trial`, optional `prefetched_upgrade` with `base_revision`, `packages`, `summary`, `reboot_required`, and optional `reboot_reason`, `publishers`, `publisher_error`, and `end_of_life` on a live host; `end_of_life` has the shape of the `upgrade --check` field); `status --plan PLAN` prints `TransactionProgress` |
| `facet list`, `variant list`, `mediator list` | Active facet rules (or per-facet/per-package resolutions), image variant map, or mediator group selections and providers |
| `config list` | `pending` vendor copies and `saved` local versions |
| `trigger list` | An array of active triggers: `trigger` (`PACKAGE:NAME`), `watch`, and `outputs` |
| `publisher list` | An array of publishers: `name`, `repository`, `track` |
| `publisher set-track --json` | An array of the installed packages the new track would downgrade: `name`, `installed`, and `available` (`null` when the track does not offer the package) |
| `publisher mirror list`, `publisher mirror rank` | Mirror candidates per publisher with source, status, timestamp, and latency |
| `boot list` | An array of boot environments (`auto_staged` is `true` for unblessed auto-staged trials). `invalid` holds the reason an entry file cannot be read, and is `null` otherwise |
| `boot rollback --dry-run`, `boot activate --dry-run` | `{"target": …, "diff": …}` previewing the target environment and package/path diff |
| `kernel livepatch status` | The running kernel's `release`, `build_id` when available, `supported` flag, and `patches` with their `enabled` and `transition` flags |
| `image diff` | Both images' metadata and their package and path changes |
| `image sbom`, `repo sbom` | Deterministic CycloneDX 1.6 (default) or SPDX 2.3 JSON SBOM for an installed image, image lock, catalog, or signed release profile |
| `repo csaf` | CSAF 2.0 `csaf_vex` JSON document for a signed release profile's advisories and VEX statements |
| `upgrade --check` | The update report, with `status`, `advisories`, `held_back`, `blockers`, `deferred_publishers`, `publisher_freshness`, `changes`, optional `payloads_cached` and `download_bytes` when updates are available, and optional `staged_trial` when a pending auto-staged trial already matches the planned upgrade, and optional `end_of_life`, an array of ended tracks with `publisher`, `track`, and `successor` |
| `recipe order` | An array of recipes, each with its packages and the recipes it follows |
| `recipe rebuilds` | The changed packages, the packages to rebuild, and their recipes |
| `repo withdrawals`, `repo obsoletions` | The current catalog's withdrawn package IDs with their manifest digests, or its obsoleted package IDs |
| `repo reproducibility list` | An array of active attested packages: `package`, `status` (`unverified`, `reproducible`, or `non-reproducible`), `attestation`, and optional `witness_key` or `reason` |

Field names are lowercase with underscores. A field without a value is
either omitted or `null`, as each command does consistently; read both as
absent.

The JSON documents follow CPS releases rather than carrying their own
format version. A release may add fields. Removing or renaming a field, or
changing its type, is a breaking change and is listed in the release notes.
[`tests/json-output.sh`](../../tests/json-output.sh) pins the shape of the
core `--json` documents to key lists under
[`tests/golden/json`](../../tests/golden/json), so regressions in those
documents cannot happen unnoticed. Files that CPS reads back, such as
saved plans and image locks, carry their own `format` and are described in
[Configuration and data formats](README.md#configuration-and-data-formats).
