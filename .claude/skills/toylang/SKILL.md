---
name: toylang
description: toylang のプログラム (`.t` ファイル) を書く・直す・読むときの手引き。文法の罠 (elif、f64 サフィックス、セミコロンなし、所有と borrow) と、`toy` コマンドによる検査・修正・問い合わせの手順。`.t` を作成・編集する前、toylang の診断 (E00xx) を読むとき、toylang の型や定義を調べるときに使う。処理系 (Rust) 自体の開発には使わない。
---

# toylang を書く

toylang は Rust に似た見た目の、改行区切りの静的型付き言語。仕様の正本は
`docs/language.md`。ここにあるのは**書くときに踏みやすい罠**と、**`toy` で
確かめる手順**だけ。

## 手順: 書いたら toy に聞く

`toy` は release ビルドを直接叩く (`cargo run` より一桁速い)。無ければ
`cargo build --release -p toy`。

このリポジトリでは `.t` を Edit / Write するたびに **`toy hook` が自動で検査**
し、誤りがあれば 1 行 1 件で差し戻してくる (`.claude/settings.json` の
PostToolUse フック)。差し戻されたら、その行を直してから先へ進む。

1. **検査** — `target/release/toy check <パッケージか .t> --format=json`
   (1 行ずつ欲しければ `--format=short`)
   - 診断は `code` (E00xx)・`file`・`span`・`suggestions[].edits`・`related`
     (関連箇所) を持つ。`toy explain E00xx` で原因と直し方
2. **修正** — machine-applicable な提案は `target/release/toy fix <パッケージ>`
   で当てて再検査まで済む (`--dry-run` で先に見られる)。`maybe-incorrect` の
   提案 (欠けた match の腕、`.clone()`) は推測なので、読んでから手で当てる
3. **問い合わせ** — 推測せずに聞く:
   - `toy query type main.t:12:9` — その位置の式 / 束縛の型
   - `toy query def main.t:9:20` / `toy query refs main.t:5:4` — 定義と参照
   - `toy query callers NAME` / `toy query callees NAME`
   - `toy api core/std/string.t` — モジュールのシグネチャ一覧 (stdlib を grep しない)
   - `toylang` プラグイン (`claude-plugin/`、`toy lsp`) が入っていれば、組み込みの
     `LSP` ツール (hover / goToDefinition / findReferences / documentSymbol /
     incomingCalls ...) が `.t` に効く。答えは `toy query` と同じ
4. **実行とテスト** — `toy run <パッケージ>`、`toy test <パッケージ>`
   (`test "名前" { assert_eq(a, b) }` ブロックを走らせる。置き場所は下の
   「テストの置き場所」)
5. **検証** (z3 があれば) — `toy verify <パッケージ> --format=json`。引数が
   整数 / bool の関数について、trap・`assert`・`ensures`・ループの
   `invariant` を破る入力を探し (走らせて確かめたものだけ報告、exit 1)、
   契約ごとに `proved` / `unproved` (理由つき) を答える。`forall i in a..b { .. }`
   と `while c invariant I { .. }` が書ける。`unproved` の理由が
   "a fact is missing" なら不変条件を強める。全入力についての性質は
   `verify "名前" { val x: u64 = any()  assume(..)  assert(..) }` に書く
   (`toy test` では乱数で 100 回、`toy verify` では全入力)
   証明の手がかりは `assert(c, m) by nonlinear_arith` (積の性質) /
   `by bit_vector` / `by { P }` (P の事実は `c` の証明にだけ使う)
   呼び出しは呼ぶ先の proved な `ensures` だけで扱われる (`--inline` で本体を追う)。
   呼び出し元で要る性質は呼ぶ先の `ensures` に書く

**`toy` はパッケージ単位で動く**: `main.t` か `src/` を持つディレクトリ
(その中の `.t` ファイルを渡してもよい)。単独の `.t` だけを置いた場所では
「no package found」になる。新しく作るなら `toy new <dir>` で雛形。
stdlib が見つからないと言われたら `TOYLANG_CORE_MODULES` にリポジトリの
`core` を指す。

## 文法の罠

- **`else if` は無い。`elif`** — `if a { } elif b { } else { }`。`else if` は E0033
- **小数リテラルはサフィックス必須** — `1.5f64` / `0.25f32`。`1.5` は E0034
  (タプル添字 `1 . 5` と読まれるため)。整数→浮動小数は `as f64`
- **セミコロンは書かない** — 文は改行で区切る。`;` は構文エラー
- **行頭の `-` と `&` は新しい式** — 前の行の続きにしたいなら、演算子を
  **前の行の末尾**に置く
- **整数リテラル** — `42u64` / `-3i64` / `7u8`。サフィックスなしの `42` は
  型を名指す位置 (注釈・引数・戻り値など) から決まり、決まらなければ `u64`。
  幅の違う整数どうしは暗黙に変換しない。`x as u8` と書く
- **関数は戻り値の型が必須**、`main() -> u64` が要る (戻り値が終了コード)
- 束縛は `val` (不変) / `var` (可変)。`val` への代入は E0044
- **`match` は網羅的** — 欠けた variant は E0035。パターンは
  `Enum::V(x)` / `Enum::V { f, .. }` / `_` / 範囲 `0u64..10u64` (半開)
- **`null` は無い** — 不在は `Option<T>`、失敗は `Result<T, E>`。
  `expr?` で早期 return、`a ?? b` で既定値。例外 (try/catch) は無く、
  回復不能なら `panic("...")`
- **所有** — `String` / `Vec<T>` / `Box<T>` は所有型で、値渡し・構造体への
  格納で**移動**する (移動後の使用は E0014)。読むだけなら `&String` / `&Vec<T>`
  で渡す。所有型の要素は `v.get(i)` ではなく `val e: &T = v.borrow(i)` (E0028)
- **文字列** — リテラルは `str`、伸びる文字列は `String::from_str("a")` と
  `push_str`。比較は `==`。補間 `"x = {x}"` の `{...}` には任意の式が書ける
  (`"{greet("b")}"` のように文字列リテラルを含んでもよい。`\"` とエスケープはしない)
- 出力は `println(x)` / `print(x)`、stderr は `eprintln(x)`
- コメントは `#` と `/* */`

## テストの置き場所

テストは**テスト専用ファイル `tests/<対象>.t`** に書く。実装のファイルには
混ぜない。`tests/*.t` は `test` ブロックだけを並べたファイルで、`main` は
要らない。パッケージのモジュールは `main.t` と同じく `<モジュール>::` で
見える。

- `tests/` から呼べるのは **`pub` の関数だけ**。private を呼ぶと E0009 になる。
  テストは公開 API を通して書く
- private 関数をどうしても直接試したいときだけ、そのモジュールの中に
  `test` を置く (`toy test` は `src/**/*.t` と `main.t` の `test` も拾う)
- `toy test <パッケージ> [FILTER]` で全部走る。名前で絞れる

## 例 (検査・実行・テストが通ることを確かめたもの)

パッケージ `ex/` の 3 ファイル。

`ex/src/text.t`:

```rust
pub fn classify(n: i64) -> str {
    if n > 10i64 { "big" } elif n > 0i64 { "small" } else { "none" }
}

pub fn parse_or_zero(s: str) -> u64 {
    parse::to_u64(s) ?? 0u64
}

pub fn total(v: &Vec<String>) -> u64 {
    var n = 0u64
    for i in 0u64..v.size() {
        val s: &String = v.borrow(i)
        n = n + s.len()
    }
    n
}
```

`ex/main.t`:

```rust
struct Point { x: i64, y: i64 }

fn main() -> u64 {
    val p = Point { x: 1i64, y: 2i64 }
    val half: f64 = 1.5f64
    var names: Vec<String> = Vec::new()
    names.push(String::from_str("ab"))
    val kind = text::classify(p.y)
    val n = text::parse_or_zero("42")
    val len = text::total(&names)
    println("{kind} {half} {n} {len}")
    0u64
}
```

`ex/tests/text.t`:

```rust
test "classify" {
    assert_eq(text::classify(20i64), "big")
    assert_eq(text::classify(0i64), "none")
}

test "parse_or_zero falls back to 0" {
    assert_eq(text::parse_or_zero("x"), 0u64)
}
```
