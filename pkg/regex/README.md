# regex

An ordered-alternative regular expression engine: pure Blood, no capabilities, no FFI. A pattern's
text is read once, compiled to a Mealy table inside a `const`, then scanned without allocating.

```rust
const WORD: regex.Compiled = regex.pattern("\\s+|\\p{L}+|[\\s\\S]", regex.ascii())?;
const SCAN: regex.Scanner = regex.reader(WORD.table, WORD.alphabet);
```

## Three engines, one parser

- `pattern(text, unicode)` / `pattern_unicode(text) -> Compiled` builds a **splitter**: `end(scanner, bytes, start)` returns
  the exclusive end of the greedy piece at `start`. A split pattern must cover every byte, so it
  ends with a catch-all. `end_open` reports `Cut.Pending` until a byte decides the piece, and
  waits for the rest of a partial UTF-8 scalar.
- `matcher(text, unicode)` / `matcher_unicode(text)` / `compile_word(text)` / `matcher_word(text, unicode) -> Matcher`
  builds a **whole-string** DFA (`matches`, `is_match`, `is_match_bytes`, `find`, `find_at`, `find_bytes`,
  `find_all`, `find_all_bytes`, `has_flat_dfa`), routing lazy quantifiers, mixed anchors, and capture
  queries (`captures`, `captures_at`, `captures_iter`, `capture_names`, `capture_index`) to PikeVM.
- `pike(text, unicode)` / `pike_unicode(text)` / `pike_from_parsed(parsed) -> Pike` (`regex_pike.blood`)
  runs a linear-time **PikeVM** with submatch `Captures` and replacement template helpers
  (`expand_template`, `expand_template_into`, `template_needs_captures`, `validate_template`).

`parse_unicode(text)` and `analyze(pattern)` expose the parsed AST and `PatternInfo`, and
`regex_prefilter.blood` derives sound whole-buffer byte prefilters from `Parsed` (including `BYTE_FREQ`),
and `regex_teddy.blood` provides a portable SIMD multi-literal prefilter (`Teddy` / `multi_literal`,
8-bucket `SlimTeddy` for 2..8 literals and 16-bucket `FatTeddy` for 9..64 literals) wired into both
`Matcher` and `Pike`. All three engines are linear-time and never backtrack: ordered NFA subsets
become a DFA (at most 256 split states and 1024 matcher states), and PikeVM keeps one active thread per
instruction per step, so `(a?){25}a{25}` costs the same on every input.

`is_match_bytes` scans raw bytes with the matcher's flat table only when the class map puts every
wide scalar in one cell; a pattern that names a wide scalar (`"é"`, `[^é]`, `\p{L}+`) or splits
them decodes the page map instead, so a UTF-8 line answers exactly what `find` on the same text
answers. A flat scan that stops at a match first checks that the bytes after it are still text.

## Language

Literals, `.` (any scalar except `\n` unless `(?s)`), `\n \r \t \f \v \0`, `\xHH` and `\x{HH}`,
`\p{Lu}` / `\P{...}` / `\p{^...}` general categories, Unicode scripts and binary properties, POSIX
bracket classes (`[[:digit:]]`, etc.), `\d`, `\w`, `\s` and their complements, `[a-z]` and `[^...]`,
`^` / `$` (whole-input, or line anchors under `(?m)`), `\A` / `\z`, mixed-anchor alternatives (`^a|b`,
routed to PikeVM in `Matcher`), `\b` / `\B` word boundaries (in `Matcher` / `Pike`), numbered `(...)`
and named `(?P<name>...)` captures (up to 64 groups), non-capturing `(?:...)`, inline flags `i`, `m`,
`s`, `u`, `x`, `U` (scoped `(?flags:...)` or group-wide `(?flags)` with `-` negation, e.g. `(?-u)`),
`|`, greedy `? * + {m} {m,} {m,n}`, lazy quantifiers (`*?`, `+?`, `??`, `{m,n}?`, or via `(?U)`),
possessive single-symbol quantifiers (`+`), and `(?!X)` over one class or scalar.

Refused by name (`Refused { from, to, why }`): lookbehind, backreferences, `(?=...)`, `(?!...)`
longer than one symbol, possessive groups, a non-front `^` or `\A` outside `(?m)`, `\Z \y \Y`,
unknown flags/properties/escapes, patterns over 4096 bytes, over 64 captures, over 512 distinct atoms,
or over 16384 nodes.

Builtin pinned **UCD 16.0.0** tables live in `ucd.blood` and `ucd_scripts.blood` (used by `*_unicode`,
`compile_word`, and `analyze`). `ucd_scripts.blood` also pins `ScriptExtensions-16.0.0.txt`, so
`lookup_script_ext_chars` answers PCRE2's bare-script sets while `lookup_script_chars` stays the
plain `Script` property. `regex.Unicode { general, properties, folding }` lets callers supply
custom UCD rows; `regex.ascii()` pins the ASCII subset.
