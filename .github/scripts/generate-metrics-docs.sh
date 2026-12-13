#!/usr/bin/env bash
# Lint: ensures every Prometheus metric defined in Rust code is documented in
# METRICS.md, and that METRICS.md does not reference non-existing metrics.
#
# Usage:  ./.github/scripts/generate-metrics-docs.sh              (lint — verify sync)
#         ./.github/scripts/generate-metrics-docs.sh --fix         (update METRICS.md and git-add)
#         ./.github/scripts/generate-metrics-docs.sh --generate    (print markdown table to stdout)
#         just generate-metrics-docs                               (via justfile recipe)

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
METRICS_DOC="$REPO_ROOT/METRICS.md"

# ── Helper: extract metrics from code ────────────────────────────────────────
# Outputs tab-separated rows:  name \t type \t description \t detail
# Requires 8 lines of trailing context to capture buckets/keys on later lines.
extract_metrics() {
	(cd "$REPO_ROOT" && grep -rA8 -E '(Simple|Multi)(Counter|Gauge|Histogram)::new\(' --exclude-dir='.git' --exclude-dir='target' --exclude-dir='.cargo' --exclude-dir='.claude' --include='*.rs' .) |
		gawk '
    /^\.\/misc\/metrics\// { next }

    # ── new ::new( call → flush previous metric and start fresh ──
    match($0, /(Observable)?(Simple|Multi)(Counter|Gauge|Histogram)::new\(/, t) {
      if (name != "") {
        detail = ""
        if (keys != "") detail = detail "keys: " keys
        if (buckets != "") { if (detail != "") detail = detail "; "; detail = detail "buckets: " buckets }
        printf "%s\t%s\t%s\t%s\n", name, type, desc, detail
      }
      name = ""; type = ""; desc = ""; buckets = ""; keys = ""
      type = t[1] t[2] t[3]
      # Try to extract name + description + keys + buckets from the same line
      if (match($0, /"(hopr_[a-z0-9_]+)"/, m)) name = m[1]
      if (name != "" && match($0, /hopr_[a-z0-9_]+",[ ]*"([^"]+)"/, d)) desc = d[1]
      if (name != "" && match($0, /&\[([^\]]+)\]/, k)) {
        keys = k[1]; gsub(/"/, "", keys); gsub(/,  */, ", ", keys)
      }
      if (name != "" && match($0, /vec!\[([0-9.,_ ]+)\]/, b)) {
        buckets = b[1]; gsub(/[_ ]/, "", buckets)
      }
      next
    }

    # ── group separator ──
    /^--$/ {
      if (name != "") {
        detail = ""
        if (keys != "") detail = detail "keys: " keys
        if (buckets != "") { if (detail != "") detail = detail "; "; detail = detail "buckets: " buckets }
        printf "%s\t%s\t%s\t%s\n", name, type, desc, detail
      }
      name = ""; type = ""; desc = ""; buckets = ""; keys = ""
      next
    }

    # ── first "hopr_..." string is the metric name ──
    name == "" && match($0, /"(hopr_[a-z0-9_]+)"/, m) { name = m[1]; next }

    # ── second quoted string is the description ──
    name != "" && desc == "" && match($0, /"([^"]+)"/, d) { desc = d[1]; next }

    # ── collect bucket values (vec![...]) ──
    name != "" && match($0, /vec!\[([0-9.,_ ]+)\]/, b) {
      buckets = b[1]; gsub(/[_ ]/, "", buckets); next
    }

    # ── collect named constant buckets ──
    name != "" && buckets == "" && match($0, /(TIMING_BUCKETS|BUCKETS)/, cb) {
      buckets = cb[1]; next
    }

    # ── collect label keys (&["key1", "key2"]) ──
    name != "" && match($0, /&\[([^\]]+)\]/, k) {
      keys = k[1]; gsub(/"/, "", keys); gsub(/,  */, ", ", keys); next
    }

    END {
      if (name != "") {
        detail = ""
        if (keys != "") detail = detail "keys: " keys
        if (buckets != "") { if (detail != "") detail = detail "; "; detail = detail "buckets: " buckets }
        printf "%s\t%s\t%s\t%s\n", name, type, desc, detail
      }
    }
  ' |
		LC_ALL=C sort -t$'\t' -k1,1
}

# ── --generate: print a column-aligned markdown table and exit ────────────────
if [[ ${1:-} == "--generate" ]]; then
	# Collect rows first to compute column widths
	extract_stderr=$(mktemp)
	trap 'rm -f "$extract_stderr"' EXIT
	rows=()
	while IFS=$'\t' read -r name type desc detail; do
		rows+=("$(printf "\`%s\`\t%s\t%s\t%s" "$name" "$type" "$desc" "$detail")")
	done < <(extract_metrics 2>"$extract_stderr")

	if [[ ${#rows[@]} -eq 0 ]]; then
		echo "ERROR: extract_metrics produced no output." >&2
		if [[ -s $extract_stderr ]]; then
			echo "stderr from extract_metrics:" >&2
			cat "$extract_stderr" >&2
		fi
		exit 1
	fi

	# Compute max width per column (start with header widths)
	headers=("Name" "Type" "Description" "Detail")
	widths=(${#headers[0]} ${#headers[1]} ${#headers[2]} ${#headers[3]})
	for row in "${rows[@]}"; do
		IFS=$'\t' read -r c1 c2 c3 c4 <<<"$row"
		((${#c1} > widths[0])) && widths[0]=${#c1}
		((${#c2} > widths[1])) && widths[1]=${#c2}
		((${#c3} > widths[2])) && widths[2]=${#c3}
		((${#c4} > widths[3])) && widths[3]=${#c4}
	done

	# Print header
	printf "| %-${widths[0]}s | %-${widths[1]}s | %-${widths[2]}s | %-${widths[3]}s |\n" \
		"${headers[0]}" "${headers[1]}" "${headers[2]}" "${headers[3]}"
	# Print separator
	printf "| %s | %s | %s | %s |\n" \
		"$(printf '%0.s-' $(seq 1 ${widths[0]}))" \
		"$(printf '%0.s-' $(seq 1 ${widths[1]}))" \
		"$(printf '%0.s-' $(seq 1 ${widths[2]}))" \
		"$(printf '%0.s-' $(seq 1 ${widths[3]}))"
	# Print rows
	for row in "${rows[@]}"; do
		IFS=$'\t' read -r c1 c2 c3 c4 <<<"$row"
		printf "| %-${widths[0]}s | %-${widths[1]}s | %-${widths[2]}s | %-${widths[3]}s |\n" \
			"$c1" "$c2" "$c3" "$c4"
	done
	exit 0
fi

# ── --fix: regenerate METRICS.md in place and stage it ─────────────────────────
if [[ ${1:-} == "--fix" ]]; then
	expected=$(bash "$0" --generate)
	echo "$expected" >"$METRICS_DOC"
	git -C "$REPO_ROOT" add "$METRICS_DOC"
	echo "METRICS.md updated and staged."
	exit 0
fi

# ── Cardinality guard ────────────────────────────────────────────────────────
# A `hopr_pix_*` metric is a bounded node-level aggregate by contract, so none of
# them may carry a label that grows with the node's history: a session id, an SSA
# index, a pseudonym, a peer or an address. Such a label stops reporting new
# values after ~2000 of them (the OTel SDK's per-instrument cardinality limit) and
# does so silently, which is issue #8305.
#
# Checked here rather than in a Rust test because the instruments live behind the
# `telemetry` feature, which no CI job enables — so a test next to them would
# never run. This script does run, on every commit, via the pre-commit hook.
DENIED_LABELS='session_id|ssa_id|ssa_index|pseudonym|peer|peerid|address|safe_address|deposit_address|target|error'

#
# Outside `hopr_pix_*`, a `session_id` label is allowed only on an observable family
# (`ObservableMulti*`), which exports live series only and removes a Session's
# series when it closes. On a `Multi*` it would never be retired: the same #8305.
check_cardinality() {
	local violations=()
	while IFS=$'\t' read -r name type _desc detail; do
		[[ $detail == keys:* ]] || continue
		local keys="${detail#keys: }"
		keys="${keys%%;*}"
		local key
		for key in ${keys//,/ }; do
			if [[ $name == hopr_pix_* && $key =~ ^($DENIED_LABELS)$ ]]; then
				violations+=("$name is labelled by '$key'")
			elif [[ $key == session_id && $type != Observable* ]]; then
				violations+=("$name is labelled by 'session_id' but is a $type, which never retires a series")
			fi
		done
	done < <(extract_metrics)

	if [[ ${#violations[@]} -gt 0 ]]; then
		echo "ERROR: unbounded metric label:" >&2
		printf '  %s\n' "${violations[@]}" >&2
		echo "" >&2
		echo "hopr_pix_* metrics are node-level aggregates and must not be keyed by an identifier" >&2
		echo "(see transport/session/src/telemetry/pix.rs). A per-Session metric must be an" >&2
		echo "ObservableMultiGauge or ObservableMultiCounter whose series is removed on close" >&2
		echo "(see transport/session/src/telemetry/mod.rs)." >&2
		return 1
	fi
	return 0
}

# ── Lint mode ────────────────────────────────────────────────────────────────

if [[ ! -f $METRICS_DOC ]]; then
	echo "ERROR: METRICS.md not found at $METRICS_DOC" >&2
	exit 1
fi

check_cardinality

# Normalize a markdown table: collapse runs of whitespace around pipes so that
# column-aligned (prettified) tables compare equal to compact ones.
normalize_table() {
	sed -E 's/[ ]+\|/|/g; s/\|[ ]+/|/g; s/\|-+/|---/g'
}

# Generate expected content and compare with the actual file (whitespace-tolerant)
expected=$(bash "$0" --generate)

if ! diff -q <(echo "$expected" | normalize_table) <(normalize_table <"$METRICS_DOC") >/dev/null 2>&1; then
	echo "ERROR: METRICS.md is out of date. Differences:"
	diff -u <(normalize_table <"$METRICS_DOC") <(echo "$expected" | normalize_table) | head -40
	echo ""
	echo "Run:  $0 --generate > METRICS.md"
	exit 1
fi

count=$(echo "$expected" | tail -n +3 | wc -l | tr -d ' ')
echo "OK: All $count metrics are in sync between code and METRICS.md."
