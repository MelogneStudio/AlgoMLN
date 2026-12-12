# LangMelogne Language Reference

## 1. Source Encoding & Lexical Rules

- **Encoding & Size**: UTF-8 source files up to **1 MiB** (`1,048,576` bytes; exceeding this triggers `E0017`). A leading UTF-8 BOM (`\u{FEFF}`) is stripped.
- **Comments**: `#` starts a single-line comment extending to `\n` or `\r\n`.
- **Indentation**: Python-style indentation with **4 spaces per indent level**.
  - Tabs are forbidden (`E0010`).
  - Indentation must be a multiple of 4 spaces (`E0012`) and cannot jump more than one level (`E0011`).
  - The first non-blank, non-comment line cannot be indented (`E0013`).
  - Blank lines, `#`-only lines, and newlines inside `(...)` or `[...]` do not affect indentation.
- **Semicolons**: `;` is not supported (`E0130`).

### Keywords

- **Hard keywords** (case-sensitive): `def`, `return`, `and`, `or`, `not`, `if`, `else`, `true`, `false`.
- **Contextual block keywords**: `state`, `on`, `while`, `score`, `portfolio` (treated as block headers unless immediately followed by `=` or an augmented assignment).
- **Contextual clause identifiers**: `enter`, `exit`, `long`, `short`, `flat`, `init`, `reset`, `weight`, `points`, `note`, `warn`, `rank`, `take`, `max_exposure`.
- **Reserved / Rejected**:
  - `use` is rejected (`E0140`).
  - Python keywords (`for`, `break`, `continue`, `class`, `import`, `lambda`, `try`, `except`, `with`, `global`, `nonlocal`, `pass`, `del`, `yield`, `async`, `await`, `raise`, `assert`, `is`, `in`) are rejected (`E0021`).
  - C-style logical symbols (`&&`, `||`, `!`) are rejected (`E0006`); use `and`, `or`, `not`.
  - Augmented assignments (`+=`, `-=`, `*=`, `/=`) are rejected (`E0154`).

---

## 2. Literals

| Kind | Examples | Notes |
|---|---|---|
| **Decimal (`Dec`)** | `1`, `1.5`, `.5`, `1_000`, `1e3`, `1.5E-3` | Base-10 `Decimal`. Hex/bin/oct (`0x`, `0b`, `0o`) and trailing dots (`1.`) are rejected (`E0003`). |
| **Percent (`Dec`)** | `40%`, `1.5%` | Numeric literal immediately followed by `%`; evaluates to `value / 100` (e.g., `40% == 0.4`). |
| **Timeframe (`Tf`)** | `1m`, `5m`, `1h`, `1d`, `2w` | Positive integer (`n > 0`, no decimal/exponent) followed by `m` (Minute), `h` (Hour), `d` (Day), or `w` (Week). Invalid forms (`0m`, `1.5h`) emit `E0005`. |
| **String (`Str`)** | `"RELIANCE"`, `'NSE'` | Single-line `'...'` or `"..."` strings. Supported escapes: `\n`, `\t`, `\\`, `\'`, `\"` (`E0007` on others). |
| **Boolean (`Bool`)** | `true`, `false` | Constant `Bool` literals. |
| **Plugin Suffix** | `20bps` *(if plugin-registered)* | Numeric literal with an extension suffix (`E0004` if no plugin registers the suffix). |

---

## 3. Types & Three-Valued Kleene Logic

LangMelogne has six internal types:

- `Dec`: Compile-time decimal constant (`ConstVal::Dec`), implicitly usable wherever `Num` is expected.
- `Num`: Floating-point (`f64`) numeric series (`NaN` represents missing/unwarmed values).
- `Bool`: Three-valued Kleene boolean series (`True`, `False`, `Unknown`).
- `Str`: String value (e.g., `position.side` or symbol name literal).
- `Position`: Opaque execution-context type (`position`); cannot be assigned to variables, passed to `def`, or annotated with `@ tf` (`E0300`).
- `Symbol`: Opaque secondary-symbol type (`symbol("...")`); cannot be assigned to variables, passed to `def`, or annotated with `@ tf` (`E0300`).

### Kleene Truth Tables

During warmup bars or when an input is `NaN`, comparisons (`close > ema20`) produce `Unknown`:

- **`not`**: `not True = False`, `not False = True`, `not Unknown = Unknown`.
- **`and`**: `False and Unknown = False`; `True and Unknown = Unknown`; `True and True = True`.
- **`or`**: `True or Unknown = True`; `False or Unknown = Unknown`; `False or False = False`.
- **`where(cond, a, b)`**: Returns `a` on `True`, `b` on `False`, `NaN` on `Unknown`.
- **Conditional `a if cond else b`**: Evaluates `a` on `True`, `b` on `False`, and `NaN`/`Unknown` on `Unknown`.

---

## 4. Expressions & Operator Precedence

Maximum expression nesting depth is **64** (`E0120`). Listed from **lowest** to **highest** precedence:

1. **Conditional**: `<then> if <cond> else <otherwise>` (right-associative `else`).
2. **Logical OR**: `or` (left-associative).
3. **Logical AND**: `and` (left-associative).
4. **Logical NOT**: `not <expr>` (right-associative prefix).
5. **Comparisons**: `==`, `!=`, `<`, `<=`, `>`, `>=` (plus plugin comparators). Supports **chained comparisons** such as `low < close < high` (desugars to `(low < close) and (close < high)` without double-evaluating `close`).
6. **Additive**: `+`, `-` (left-associative).
7. **Multiplicative**: `*`, `/` (left-associative).
8. **Unary**: `+`, `-` (right-associative prefix).
9. **Power**: `**` (binds tighter than unary on the left: `-2**2` is `-(2**2) = -4`; right-hand side allows unary: `2**-1 = 0.5`).
10. **Postfix** (left-to-right):
    - **Call**: `f(arg1, kw=arg2)` (`E0110` if positional after keyword; `E0111` on duplicate keyword).
    - **Indexing**: `x[k]` where `k` must be a constant non-negative integer `>= 0` (`E0310` negative, `E0311` non-constant, `E0112` empty, `E0113` slice). `x[0]` is a no-op; `x[1]` is the previous bar on `x`'s clock.
    - **Attribute access**: `x.attr` (multi-output indicators, `position.*`, `symbol(...).*`).
    - **Clock annotation**: `x @ tf` (e.g., `close @ 1d`).
11. **Primary**: literals, identifiers, `(expr)`.

---

## 5. Statements & Program Structure

### Assignments
```mln
fast = ema(close, 9)
```
- Only plain identifiers are valid targets (`E0153` on non-identifiers; `E0100` with hint on tuple unpacking `a, b = ...`).
- Variables must be defined before use (`E0202`), cannot be redefined in the same scope (`E0201`), and cannot shadow built-ins (`E0203`).
- Unused variables emit warning `W0201`.

### Required Outputs
Every strategy must define both:
- `entry` (`Bool`)
- `exit` (`Bool`)

unless the program defines at least one `score` module (which produces scored outputs via `weighted_score()`). Missing `entry`/`exit` emits `E0220`; non-`Bool` emits `E0300`.

### User-Defined Functions (`def`)

Single-expression form:
```mln
def spread(a, b = 0) = abs(a - b)
```

Block form:
```mln
def zscore(x, n = 20):
    m = sma(x, n)
    s = std(x, n)
    return (x - m) / s
```

Rules:
- Required parameters cannot follow parameters with defaults (`E0116`); duplicate parameter names emit `E0115`.
- Block bodies may only contain local assignments (`E0119`), cannot contain nested `def` (`E0117`), and must end with `return <expr>` (`E0118` / `E0150`).
- Recursion and mutual recursion are disallowed (`E0210`); max call nesting depth is 64 (`E0210`).
- Functions use **lexical scoping** and are monomorphized/inlined per call site (each call site receives its own state slots).
- `Position` and `Symbol` values cannot be passed to or returned from `def` (`E0300`).

### Persistent State (`state`, `on`, `while`)

Declare persistent bar-to-bar state with `state`:
```mln
state peak:
    init = 0.0
    reset = enter   # optional: enter | exit | <Bool expr>
```
Mutate state variables conditionally with `on` (edge-triggered) and `while` (level-active):
```mln
on enter:
    peak = high

while long:
    peak = max(peak, high)
```
- Allowed `on` triggers: `enter`, `exit`, or any `Bool` expression.
- Allowed `while` guards: `long`, `short`, `flat`, or any `Bool` expression.
- Only previously declared `state` variables may be assigned inside `on` / `while` (`E0200` if unknown, `E0230` if immutable variable).
- When a `state` declaration has a syntax error, the checker still binds the variable name with an error type to suppress cascading `E0200` diagnostics on subsequent uses.

> **Tip**: For common trailing-high or anchored-sum patterns, `highest_since(reset, x)` and `cumsum_since(reset, x)` can replace explicit `state`/`on`/`while` blocks.

### Scoring Modules (`score`) & Portfolio (`portfolio`)

```mln
score trend weight 0.6:
    fast = ema(close, 20)
    slow = ema(close, 50)
    points 60 if fast > slow
    points 40 if close > fast
    note "uptrend" if fast > slow
    warn "extended" if rsi(close, 14) > 80

score volume_conf weight 0.4:
    points 100 if volume > sma(volume, 20)

total = weighted_score()
entry = total >= 70
exit = total < 40

portfolio:
    rank total
    take 5
    max_exposure 80%
```
- `score <name> weight <expr>`: `<name>` must be unique (`E0201`). Body contains local assignments and `points` / `note` / `warn` clauses (optionally gated by `if <Bool expr>`).
- `weighted_score()` returns a normalized `[0, 100]` `Num` score across all `score` blocks. It must appear **after** all `score` blocks (`E0202`), **outside** any `score` block (`E0300`), and on the **base clock** (`E0401`).
- `portfolio:` (at most one per file, `E0201`) accepts optional `rank <Num>`, `take <ConstPosInt>`, and `max_exposure <Num>` directives.

---

## 6. Built-In Identifiers & Attributes

| Identifier | Type | Attributes / Usage |
|---|---|---|
| `open`, `high`, `low`, `close`, `volume` | `Num` | Primary symbol OHLCV series on the ambient clock. |
| `position` | `Position` | `.side` (`Str`: `"long"`, `"short"`, `"flat"`), `.entry_price` (`Num`), `.bars_held` (`Num`), `.pnl` (`Num`). |
| `symbol("NAME")` | `Symbol` | Requires non-empty constant string. Attributes: `.open`, `.high`, `.low`, `.close`, `.volume` (`Num`), `.stale` (`Bool`). |
| `bollinger(...)` | `Num` | Default scalar value is `.upper`. Attributes: `.upper`, `.mid`, `.lower`. |
| `macd(...)` | `Num` | Default scalar value is `.hist`. Attributes: `.line`, `.signal`, `.hist`. |

*(Tuple unpacking such as `up, mid, lo = bollinger(...)` is not supported; assign `bb = bollinger(...)` and read `bb.upper`, `bb.mid`, `bb.lower`.)*

---

## 7. Multi-Timeframe Clocks (`@ tf`)

- Default base clock is `1m` (`CheckConfig::default()`).
- Use `expr @ tf` (e.g., `ema(close, 20) @ 1h` or `close @ 1d`) to evaluate `expr` on a coarser timeframe `tf`.
- Equivalent durations (`60m` and `1h`, `1440m` and `1d`, `10080m` and `1w`) canonicalize to the same clock and share CSE nodes.
- **Clock compatibility**:
  - A finer clock cannot be used inside a coarser `@ tf` context (`E0401`, e.g., `(close @ 5m) @ 1h`).
  - `@` cannot be applied to a compile-time constant (`E0402`, e.g., `10 @ 1h`).
  - When a coarser series is combined with a finer series (e.g., `close > ema(close, 20) @ 1d`), the coarser series is aligned to the finer clock using the most recently **completed** bar on the venue `SessionCalendar` (no lookahead).
