# LangMelogne Diagnostics & Error Codes

## 1. Lexer Errors (`E00xx` — `mln-lang`)

| Code | Meaning & Common Fix |
|---|---|
| `E0001` | Invalid character (e.g., stray `%`, lone `\r`, NUL, `&`, `\|`). |
| `E0002` | Unterminated string literal. |
| `E0003` | Malformed number (non-decimal radix like `0xFF`, trailing dot `1.`, or decimal overflow). |
| `E0004` | Unknown number suffix (no loaded plugin registers the suffix). |
| `E0005` | Invalid timeframe literal (e.g., `0m`, `1.5h`; requires positive integer + `m`/`h`/`d`/`w`). |
| `E0006` | Unsupported operator symbol (`&&`, `\|\|`, `!`); use `and`, `or`, `not`. |
| `E0007` | Invalid string escape; only `\n`, `\t`, `\\`, `\'`, `\"` are valid. |
| `E0010` | Tab character in indentation; use 4 spaces per level. |
| `E0011` | Indentation jumped more than one level. |
| `E0012` | Indentation is not a multiple of 4 spaces. |
| `E0013` | First non-blank line of the file is indented. |
| `E0014` | Unmatched closing bracket (`)` or `]`). |
| `E0015` | Unclosed bracket at end of file. |
| `E0017` | Source exceeds maximum size (`1 MiB`). |
| `E0021` | Unsupported Python keyword (`for`, `import`, `lambda`, `class`, etc.). |

## 2. Parser Errors (`E01xx` — `mln-lang`)

| Code | Meaning & Common Fix |
|---|---|
| `E0100` | Unexpected token. Includes specialized hints for tuple unpacking (`use bb = bollinger(...) and bb.upper`) and malformed `state` headers. |
| `E0101` | Expected expression. |
| `E0102` | Expected identifier. |
| `E0103` | Expected closing bracket. |
| `E0110` | Positional argument after keyword argument. |
| `E0111` | Duplicate keyword argument in call. |
| `E0112` | Empty index `x[]`. |
| `E0113` | Slice indexing `x[a:b]` is not supported; use constant lag `x[k]`. |
| `E0114` | Expected timeframe literal after `@`. |
| `E0115` | Duplicate parameter name in `def`. |
| `E0116` | Required parameter after a parameter with a default value. |
| `E0117` | Nested `def` inside another `def` is not allowed. |
| `E0118` | `def` block is missing its final `return <expr>`. |
| `E0119` | Only variable assignments are allowed before `return` in a `def` block. |
| `E0120` | Expression nesting exceeds `64` levels. |
| `E0130` | `;` statement separator is not supported. |
| `E0140` | Block keyword or feature (`use`, unknown block) not available in this version. |
| `E0150` | `return` outside `def`, or not the final statement in `def`. |
| `E0152` | Expression statement has no effect (must assign or return). |
| `E0153` | Invalid assignment target (must be a plain identifier). |
| `E0154` | Augmented assignment (`+=`, `-=`, etc.) is not supported. |
| `E0155` | Unexpected indentation. |
| `E0199` | Diagnostic limit reached; remaining errors suppressed. |

## 3. Name Resolution & Structure (`E02xx`, `W02xx` — `mln-check`)

| Code | Meaning & Common Fix |
|---|---|
| `E0200` | Unknown identifier, function, or `state` variable. |
| `E0201` | Redefinition of variable, `def`, `score`, or `portfolio` block. |
| `E0202` | Use before definition, or `weighted_score()` called before all `score` blocks are defined. |
| `E0203` | Cannot shadow built-in (`open`, `high`, `low`, `close`, `volume`, `position`, `symbol`, or built-in operator). |
| `E0210` | Recursive `def` or `def` call depth exceeds `64`. |
| `E0220` | Missing required `entry` or `exit` output (when no `score` block is present). |
| `E0230` | Assignment inside `on` or `while` targets an immutable variable instead of a `state` variable. |
| `W0201` | *(Warning)* Unused variable, local, `def`, or `state` variable. |

## 4. Type Checking (`E03xx` — `mln-check`)

| Code | Meaning & Common Fix |
|---|---|
| `E0300` | Type mismatch (e.g., `entry` not `Bool`, assigning/passing `Position` or `Symbol`, `weighted_score()` inside `score`). |
| `E0301` | Wrong arity, duplicate argument, or calling a non-callable value. |
| `E0302` | Unknown keyword argument name. |
| `E0303` | Argument type mismatch (e.g., non-constant integer where `ConstPosInt` is required). |
| `E0310` | Negative lag index `x[-1]` (lookahead is forbidden). |
| `E0311` | Non-constant lag index `x[n]` where `n` is a series. |

## 5. Clock & Multi-Timeframe (`E04xx` — `mln-check`)

| Code | Meaning & Common Fix |
|---|---|
| `E0401` | Finer clock used inside or aligned to a coarser `@ tf` clock, or `weighted_score()` called off the base clock. |
| `E0402` | `@ tf` applied to a compile-time constant expression. |

## 6. IR & Plugin-DSL Diagnostics (`E0500`, `E07xx`, `W0701`)

| Code | Crate | Meaning |
|---|---|---|
| `E0500` | `mln-cli` | IR lowering failure (`IrError::MissingOutputs` or `IrError::Unsupported`). |
| `E0700` | `mln-plugin` | Plugin DSL name collides with a core keyword, built-in, or existing operator. |
| `E0701` | `mln-plugin` | Plugin attempted DSL registration without `Capability::RegisterDsl`. |
| `E0702` | `mln-plugin` | Program uses a plugin syntax form (`suffix`, `block`, comparator, or `ns.fn`) with no registered provider. |
| `E0703` | `mln-plugin` | Plugin operator call error (unknown named argument, duplicate argument, positional after named, too many arguments, or missing required argument). |
| `E0704` | `mln-plugin` | Plugin trapped during candle evaluation. |
| `E0705` | `mln-plugin` | Plugin exhausted per-call fuel budget. |
| `E0706` | `mln-plugin` | Backtest cannot skip a required plugin or an optional plugin missing a `default_value` (corresponds to `skip_default` in `algomln-plugin`). |
| `W0701` | `mln-plugin` | *(Warning)* Plugin exceeded slow-execution budget after 1000 candles. |
