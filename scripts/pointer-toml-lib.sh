# shellcheck shell=bash
# Shared reader for pointer-records.toml. Source this; do not execute it.
#
# ## Why a hand-rolled reader rather than a TOML library
#
# The freshness gate is a CI job whose only purpose is to check. Giving it a
# Python or Rust TOML dependency makes the gate itself something that can fail
# to install, and a gate that cannot run is a gate that reports nothing. The
# schema is ours and is a handful of scalar keys per `[[record]]` block.
#
# ## Why it is SHARED rather than copied
#
# There were two near-identical copies of these functions, in the gate and in
# the signer. A parsing fix applied to one would not reach the other, and the
# two disagreeing about what a record says is the worst failure available here:
# the signer would write something the gate reads differently, or vice versa.
# One copy, sourced by both.
#
# ## What the parsing handles, and what it deliberately does not
#
# Handled: whitespace around `=`, quoted and bare values, and a trailing
# `# comment` after either. A `#` INSIDE a quoted value survives correctly,
# because a quoted value is taken up to its closing quote.
#
# NOT handled: any other way TOML allows the same thing to be written, such as
# leading indentation, `[[ record ]]`, quoted keys, multi-line values, arrays or
# inline tables. Every pattern anchors `[[record]]` and the key at column zero,
# which is what stops a mention of either inside a comment from contributing a
# phantom record or field.
#
# Skipping such a line would fail OPEN: a record whose header is not recognised
# is not counted, so it is never checked, signed or published, and everything
# reports success. So pointer_check_layout refuses a file with any line outside
# the subset read here, and pointer_record_count, which every script calls
# before it goes through the records, runs it first.
#
# Also not handled, and not refused: a DUPLICATE key within one block. The first
# occurrence wins, where real TOML would reject the file. The signer writes this
# file, so a duplicate means a bad merge or a hand-edit.

# Fails, naming the lines, if FILE has any line this reader would not see.
#
# A list of what is allowed rather than of what is not, because TOML has more
# ways to spell a record than anyone will think to forbid. Allowed: blank lines,
# comments (indented or not), `[[record]]`, and `key = "string"` or
# `key = integer` starting at column zero. A string may not contain a backslash,
# because the reader does not decode escapes. CRLF line endings are refused too.
pointer_check_layout() {
    local bad
    bad="$(awk '
        /\r/ { sub(/\r$/, " (ends in a carriage return)"); print "    line " NR ": " $0; next }
        /^[ \t]*(#.*)?$/ { next }
        /^\[\[record\]\][ \t]*(#.*)?$/ { next }
        /^[a-z_]+[ \t]*=[ \t]*("[^"\\]*"|[0-9]+)[ \t]*(#.*)?$/ { next }
        { print "    line " NR ": " $0 }
    ' "$1")" || return 1
    [ -z "$bad" ] && return 0
    echo "ERROR: $1 has line(s) the pointer scripts do not read:" >&2
    printf '%s\n' "$bad" >&2
    echo "       They may be valid TOML, but a record written this way would never be" >&2
    echo "       checked, signed or published. Write each header as [[record]] and each" >&2
    echo "       field as key = \"string\" or key = integer, on one line, not indented. Key" >&2
    echo "       names are lowercase letters and _, and strings have no backslash." >&2
    return 1
}

# Prints the value of KEY inside the Nth [[record]] block of FILE.
#   pointer_field <file> <n> <key>
pointer_field() {
    awk -v want="$2" -v key="$3" '
        function unquote(v) {
            sub("^" key "[ \t]*=[ \t]*", "", v)
            if (substr(v, 1, 1) == "\"") {
                # Quoted: take up to the closing quote, so a trailing comment
                # (or a "#" inside the value) cannot leak in.
                v = substr(v, 2)
                idx = index(v, "\"")
                if (idx > 0) v = substr(v, 1, idx - 1)
            } else {
                sub(/[ \t]*#.*$/, "", v)   # bare value: drop a trailing comment
                gsub(/^[ \t]+|[ \t]+$/, "", v)
            }
            return v
        }
        /^\[\[record\]\]/ { i++; next }
        i == want && $0 ~ "^" key "[ \t]*=" { print unquote($0); exit }
    ' "$1"
}

# Prints the value of a top-level KEY in FILE (anything before the first record).
#   pointer_top_field <file> <key>
pointer_top_field() {
    awk -v key="$2" '
        function unquote(v) {
            sub("^" key "[ \t]*=[ \t]*", "", v)
            if (substr(v, 1, 1) == "\"") {
                v = substr(v, 2)
                idx = index(v, "\"")
                if (idx > 0) v = substr(v, 1, idx - 1)
            } else {
                sub(/[ \t]*#.*$/, "", v)
                gsub(/^[ \t]+|[ \t]+$/, "", v)
            }
            return v
        }
        /^\[\[record\]\]/ { exit }
        $0 ~ "^" key "[ \t]*=" { print unquote($0); exit }
    ' "$1"
}

# Number of [[record]] blocks in FILE. Refuses to return zero, or to count a
# file with lines this reader does not see (pointer_check_layout).
#
# `grep -c` exits 1 when it matches nothing, so under `set -e` an empty registry
# killed the caller with a bare exit code and NO message — swallowing the
# caller's own "no [[record]] blocks" error in exactly the case that message
# exists for. This says the same thing out loud and still fails.
#
# The `|| true` below suppresses grep's exit code ONLY so this function can
# report the reason itself; it must never be relaxed into simply returning 0.
# Every caller multiplies this number into a `seq 1 $N` loop, so a quiet 0 turns
# each of them into a loop that runs zero times and then reports success over
# nothing — a publish script printing "All 0 record(s) published AND verified
# from the network" having published nothing at all. That is a fail-CLOSED bug
# traded for a fail-OPEN one. Failing stays the point; the only thing fixed here
# is that it now says why. Callers guard the result as well, so an empty
# registry is still refused where `set -e` is off.
pointer_record_count() {
    local n
    pointer_check_layout "$1" || return 1
    n="$(grep -c '^\[\[record\]\]' "$1" || true)"
    if [ "${n:-0}" -eq 0 ]; then
        echo "ERROR: no [[record]] blocks in $1 — the registry is empty, so there is" >&2
        echo "       nothing to check, sign or publish. This is a hard failure: an empty" >&2
        echo "       registry is not 'zero work to do', it is a registry that lost its" >&2
        echo "       records." >&2
        return 1
    fi
    printf '%s\n' "$n"
}

# Every app_id in FILE, one per line.
pointer_app_ids() {
    awk '
        /^app_id[ \t]*=/ {
            v = $0
            sub("^app_id[ \t]*=[ \t]*", "", v)
            if (substr(v, 1, 1) == "\"") {
                v = substr(v, 2); idx = index(v, "\""); if (idx > 0) v = substr(v, 1, idx - 1)
            } else {
                sub(/[ \t]*#.*$/, "", v); gsub(/^[ \t]+|[ \t]+$/, "", v)
            }
            print v
        }
    ' "$1"
}

# The 1-based index of the record carrying APP_ID in FILE, or empty.
#
# Records are looked up BY app_id and never by position. Position-matching
# means reordering two blocks makes each index compare two DIFFERENT apps, so
# a version-regression check keyed on it skips every record at once — in a diff
# where nothing signals "skip me".
pointer_index_of_app() {
    awk -v want="$2" '
        /^\[\[record\]\]/ { i++; next }
        /^app_id[ \t]*=/ {
            v = $0
            sub("^app_id[ \t]*=[ \t]*", "", v)
            if (substr(v, 1, 1) == "\"") {
                v = substr(v, 2); idx = index(v, "\""); if (idx > 0) v = substr(v, 1, idx - 1)
            } else {
                sub(/[ \t]*#.*$/, "", v); gsub(/^[ \t]+|[ \t]+$/, "", v)
            }
            if (v == want) { print i; exit }
        }
    ' "$1"
}
