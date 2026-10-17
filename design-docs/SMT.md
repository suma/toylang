# SMT — SMT ソルバで契約を静的に証明する

> **状態: §10.3 の「panic に到達する入力の報告」だけ landing
> (2026-10-17、`toy verify`、§11)。** 契約の証明 (S0〜S4) は未着手で、
> 各段の着手条件を満たしてから進める (§8)。
>
> 関連: [`GUARD_ELISION.md`](GUARD_ELISION.md) (事実の供給源と健全性)、
> [`docs/design_by_contract.md`](../docs/design_by_contract.md) (契約の書き方)、
> [`VEC_CONTRACTS.md`](VEC_CONTRACTS.md) (stdlib の契約候補)、
> [`EFFECT_SYSTEM.md`](EFFECT_SYSTEM.md) (純粋性の判定)

## 0. 先に結論

- **目的は「事実の推論」を 1 つの決定手続きにまとめること。** 今は
  `ContractFacts` (guard 消去)、C4 の定数引数検査 (`E0018`)、DBC-LISKOV
  (`E0023`)、範囲パターンの区間集合、`--check` の乱数探索が、それぞれ
  手作りの近似で同じ種類の問いに答えている
- **toylang の整数の意味論は SMT の bitvector 理論とほぼ 1 対 1 に対応する**
  (`+` / `*` は wrap = `bvadd` / `bvmul`、trap する演算は「証明すべき
  条件」になる)。近似なしで符号化できるのが、他の静的解析ではなく SMT を
  選ぶ理由
- **ソルバは外部プロセスとして呼び、リンクしない。** SMT-LIB2 のテキストを
  子プロセスに流す。既定は z3、bitvector の重いクエリ向けに Bitwuzla を
  差し替えられるようにする (§3)。workspace に C++ のビルドを持ち込まない
- **最初の段 (S0) はコード生成に一切影響させない。** `toy verify` が
  proved / refuted / unknown を報告するだけ。lowering が証明を使う
  (guard を消す) のは S2 からで、そこで初めて健全性の議論が要る (§6)
- **refuted は反例を tree-walker で再実行して確かめてから報告する** (§5)。
  再実行で契約が破れなければ、それは利用者の誤りではなく符号化のバグ
- **やらないこと**: ヒープの形の証明 (分離論理が要る)、f64 の証明、停止性、
  `unsafe fn` の本体 (§7)
- **契約以外にも使う** (§10): drop flag や境界検査の削除、panic に到達する
  入力の報告と `requires` の提案、テスト入力の生成、SoA レイアウトの証明。
  ただし**型検査の合否はソルバに依存させない**

## 1. 今ある推論と、その限界

| 既存の仕組み | 実装 | 限界 |
|---|---|---|
| guard 消去 (CONTRACT-ELISION / GUARD-ELISION) | `compiler_lower/src/contract_facts.rs` | 事実の領域が `nonzero` / `nonneg` / `not_minus_one` / `below(x, N)` / `at_least(a, b)` だけ。`below_sym` と区間領域は GUARD_ELISION「この先」に積まれている |
| `requires` 由来の事実 | 同上 `from_requires` | **`--release` では使えない** (契約を検査しないので)。メモリ安全の検査を、検査されない主張を根拠に外せないため |
| 定数引数の契約違反 (C4) | `frontend/src/type_checker/contract_purity.rs` | 引数が全部定数の呼び出しだけ |
| 事前条件の強化拒否 (DBC-LISKOV) | `type_checker/trait_decl.rs::check_trait_conformance_with_args` | impl に trait に無い `requires` があれば一律に `E0023`。「trait の条件から impl の条件が導ける」場合も拒否する |
| 契約のプロパティテスト (`--check`) | `interpreter/src/property.rs` | 一様乱数 + shrink。狭い `requires` は棄却され続け、境界の反例は運次第。`ptr` フィールドを持つレシーバの method は対象外 |
| match の網羅性・到達性 | 型検査器 (範囲は区間集合) | guard 付きの腕 (`_ if ...`) は判定しない |

どれも「この条件のもとで、この式は成り立つか」を答えている。SMT は
これに共通の答え方を与える。

## 2. 何に効くか (利用者から見た変化)

1. **契約の静的検証** (`toy verify`)。`ensures` が body から導けるか、
   呼び出しごとに callee の `requires` が成り立つかを判定し、破れるなら
   具体的な引数を出す:

   ```text
   main.t:12:9: E0051 call may violate `requires b != 0u64` of `div`
     counterexample: b = 0 (from `n - m` with n = 3, m = 3)
   ```

2. **release でも効く guard 消去** (S2)。全呼び出し側で `requires` が
   証明できた関数は、その契約が検査されなくても成り立つ。GUARD_ELISION
   が `--release` で諦めていた分を取り戻す。

3. **`--check` の種** (S1)。ソルバが `requires` を満たし `ensures` を
   破る入力を直接作る。乱数探索の前に試すので、境界の反例が確実に出る。

4. **E0023 の正確化** (S3)。`trait.requires ⇒ impl.requires` が証明
   できれば impl 側の `requires` を許す。逆向きに `impl.ensures ⇒
   trait.ensures` も検査できる (今は `ensures` を足すのは自由で、
   弱めても検出されない)。

5. **stdlib の契約を強くする** (S3)。
   - `core/std/math.t` の `isqrt_u64` は、上限側 (`x < (r+1)^2`) が
     書けない理由をコメントで説明している (`(r+1)^2` が wrap するため)。
     ソルバ内部では幅を広げた bitvector で考えられるので、`ensures` の
     中だけ「wrap しない算術」を使う手段があれば上限まで書ける (§9 の
     未決 4)
   - ビット操作 (`popcount` / `trailing_zeros` の手書き版) と素朴な定義の
     等価性
   - `hex` / `base64` の出力長、`Span::load16` の境界検査の冗長性
   - `Vec` / `String` は **`len` / `cap` / オフセットの算術に限る**。
     VEC_CONTRACTS の B (長さの状態遷移についての `ensures`) は
     この範囲で証明できる

6. **処理系の書き換え規則の検証** (S4)。`compiler_lower` の定数畳み込みや
   書き換えを「元の式 ≡ 書き換え後」として証明する (Alive2 や、Cranelift
   の ISLE 検証と同じ方式)。narrow 整数の trap、`as` の飽和キャスト、
   SIMD の lane 演算など、バックエンド間で答えが割れやすい箇所が対象。
   開発用の道具で、利用者のビルドには入らない。

## 3. ソルバと Rust 側の部品

| ソルバ | 役割 | 理由 |
|---|---|---|
| **z3** | 既定 | 理論が最も広い (BV・整数・配列・未解釈関数・量化子)。事例と資料が多い |
| **Bitwuzla** | BV の重いクエリ向けの代替 | bitvector と浮動小数点の専門 (Boolector の後継) |
| **cvc5** | 交差検証 | 2 つ目のソルバで答えを突き合わせる |

**リンクしない理由**: z3 を静的リンクすると z3 本体の C++ ビルドが
workspace に入り、BUILD-PERF で詰めてきたビルド時間と衝突する。
SMT-LIB2 は共通語なので、外部プロセスにすればソルバを設定 1 つで
差し替えられ、2 つのソルバで答えを突き合わせることが符号化のバグを
見つける手段にもなる (consistency harness と同じ考え方)。

**Rust 側**: SMT-LIB2 の S 式を組み立てて子プロセスとやり取りする
`easy-smt` を第一候補にする (pure Rust で依存が軽い。Cranelift の ISLE
検証も同じ構成)。**実装では依存を足さず自前にした** (§11):
必要なのは「1 行送る」「`check-sat` の答えを読む」「`get-value` の
括弧を数える」の 3 つで、200 行で済んだため。

**ソルバの場所**: `TOY_SMT_SOLVER=/path/to/z3` か、`PATH` 上の `z3`。
見つからなければ `toy verify` はそう言って exit 1、それ以外のコマンドは
SMT を使わない (S2 以降も、ソルバが無ければ guard を消さないだけ)。
`toy version -v` にソルバのパスとバージョンを出す (パスが無ければ
既存の行と同じく警告)。

## 4. 符号化

**入力は型検査済みの AST** (書き換え後)。IR ではなく AST にするのは、
契約がそこにあること、診断に元の位置が要ること、`toy query` / LSP と
同じ木を見られることが理由。S2 で lowering に結果を渡す口は §6。

| toylang | SMT |
|---|---|
| `u8`〜`u64` / `i8`〜`i64` / `usize` / `char` | `(_ BitVec w)`。符号は演算側で区別 (`bvult` / `bvslt`、`bvudiv` / `bvsdiv`) |
| `bool` | `Bool` |
| `+` / `*` / 符号付き `-` / ビット演算 / シフト | `bvadd` / `bvmul` / `bvsub` / `bvand` ... (wrap はそのまま) |
| 符号なし `-` / `/` / `%` / 符号付き `MIN / -1` / 配列添字 | **証明すべき条件** (RUNTIME-TRAP の guard と同じ条件) を出し、続きはその条件を仮定して符号化する |
| `as` | `zero_extend` / `sign_extend` / `extract` (飽和キャストは `ite`) |
| `if` / `elif` / `match` (整数・bool・enum の tag) | `ite` と経路条件 |
| scalar だけの struct / tuple | フィールドごとの変数に展開 |
| enum | tag の bitvector + variant ごとの payload 変数 |
| 呼び出し | **callee の契約で要約する** (modular): 呼び出し点で `requires` を証明すべき条件として出し、戻り値は新しい変数として `ensures` を仮定する。body は見ない |
| `old(e)` / `&mut self` | 入口の値のコピーと、呼び出し後の新しい変数 |
| ループ | 書かれうる変数をループ後に未知の値にする (健全だが弱い)。ループ不変条件の構文は §9 の未決 2 |
| `f64` / `f32` / `str` / `ptr` / heap 読み / closure / `dyn` / `extern` | **未知の値** (未解釈関数か自由変数)。これに依存する証明は unknown になる |

**健全性の向き**: 符号化で迷ったら、**値を未知にする側に倒す**。
間違えても「証明できない」になるだけで、「誤って証明した」にはならない。
GUARD_ELISION の「書きうるなら事実を取らない」と同じ向き。

**呼び出しを契約で要約する**ので、callee が契約を持たなければ戻り値は
何も分からない。stdlib に契約を足すほど利用者のコードの証明が通る
— VEC_CONTRACTS の B を入れる動機がここで 1 つ増える。

## 5. 結果の 3 値と、反例の再実行

| 結果 | 意味 | 報告 |
|---|---|---|
| proved | 条件の否定が unsat | `--format=json` では出す。text では件数だけ |
| refuted | sat で、モデル (反例) が取れた | **反例を再実行して確かめてから** `E0051` |
| unknown | 打ち切り、または未知の値に依存 | 何に依存したかを 1 行 (`depends on f64 parameter x`) |

**反例の再実行**: refuted のモデルから引数を作り、`--check` と同じ経路
(`interpreter/src/property.rs` の trial、tree-walker) で走らせる。

- 再実行で契約が破れた → 利用者への診断。値は再実行で観測した値を出す
- 破れなかった → **符号化のバグ**。利用者には unknown として出し、
  `TOY_SMT_DEBUG=1` で SMT-LIB とモデルを出す。テストでは失敗にする

これで「ソルバが言ったから」ではなく「実際に走らせたら破れた」だけを
利用者に見せられる。反例は `--check --seed` と同じく再現可能。

**severity**: 再実行で確かめた refuted は誤りなので、E0018 と同様に
最初は**警告**で入れ、誤報が出ないことを stdlib と example 全体で
確かめてからエラーにするか決める (§9 の未決 1)。

## 6. 証明をコード生成に使う (S2 以降の健全性)

GUARD_ELISION が `--release` で `requires` を使わないのは
「検査されない主張を根拠に検査を外さない」ためだった。SMT の証明は
検査ではなく**全呼び出し側での成立**を示すので、この根拠を置き換えられる。

**規則**: 関数 `f` の `requires` 節 `c` について、

> プログラム中の `f` の**全**呼び出し点で `c` が proved なら、`c` を
> 静的な事実として扱い、`--release` でも `f` の body の guard 消去に使う。

全呼び出し点を数えられる理由と、数えられない場合:

- toylang のビルドはプログラム全体 (stdlib 込み) を統合してから
  lowering するので、呼び出し点は有限で全部見える
- **関数名を値として渡す** (FN-NAME-AS-VALUE) と、型検査器が
  `fn(x) { f(x) }` という closure に書き換える。その中の `f(x)` の `x` は
  未知なので証明できず、規則は自然に成り立たない (特別扱い不要)
- `dyn` 経由の呼び出しは trait の `requires` で検査する (DBC-LISKOV に
  より impl は trait 以上を要求しない) ので、trait 側で証明すればよい
- `test` ブロックや `--check` の trial からの直接呼び出しも呼び出し点に
  数える。`--check` は契約を検査するモードなので影響しない

**消費側**: `ContractFacts` に「証明済み」という第 3 の供給源を足す。
事実の領域は今のまま (`nonzero` / `below` ...) で、`from_requires` が
release で空を返している分岐を「証明済みの節だけ読む」に変える。
符号化から直接 guard を判定する形 (guard ごとにソルバに問う) は、
領域の拡張 (`below_sym` / 区間) が要るときに測ってから。

**4 実行系の一致**: guard 消去は共有の lowering で行うので、IR VM /
JIT / AOT は同じ IR を見る。tree-walker は guard を残すが、証明が
正しければその guard は発火しないので答えは一致する。**証明が誤って
いれば guard の無いアクセスになる**ので:

- consistency / example_consistency を SMT 有りと無しの両方で回す
- `--heap-check=poison` を SMT 有りのビルドで回す
- 2 つのソルバで同じ証明が通ることをテストで確かめる (片方だけ proved
  なら符号化か片方のソルバの問題)

**ビルドの鮮度**: 証明がコード生成を変えるので、BUILD-TOOL D6 の
stamp にソルバのパスとバージョンを入れる。ソルバを入れ替えたら
再ビルドになる。

## 7. やらないこと

- **ヒープの形** (`Vec` の要素の中身、`Box` の連鎖、別名関係)。分離論理か
  それに相当する仕組みが要り、SMT だけでは届かない。`Vec` は長さ・容量・
  オフセットの算術に絞る
- **f64 / f32**。SMT には浮動小数点の理論があるが重く、toylang の
  `print` 規約や飽和キャストまで正しく符号化する価値は今は見えない。
  未知の値として扱う
- **停止性**。ループと再帰は打ち切らない前提で扱う (partial correctness)
- **`unsafe fn` の body**。生メモリを読み書きする本体は検証の対象外で、
  呼び出し側からはその契約だけを見る
- **SMT が言ったことを利用者への唯一の根拠にすること**。refuted は
  再実行で確かめ (§5)、proved はコード生成に使う前に多重に検査する (§6)

## 8. 段階と着手条件

| 段 | 内容 | 着手条件 |
|---|---|---|
| **S0** | scalar だけの関数の `requires` / `ensures` と呼び出し点を符号化し、`toy verify [--format=json]` で proved / refuted / unknown を報告。反例は再実行で確かめる。コード生成には影響しない | なし。§11 の `interpreter/src/verify/` を広げる形で、`toy verify` に契約の結果を足す |
| **S1** | refuted の反例と、ソルバが作った境界の入力を `--check` の最初の試行にする | S0 の反例再実行が stdlib と example 全体で誤報ゼロ |
| **S2** | 全呼び出し点で証明された `requires` を `ContractFacts` の供給源にし、`--release` でも guard を消す (§6) | GUARD_ELISION と同じく**実プログラムで guard のコストを測ってから**。SMT 有り無しの consistency を CI に入れる |
| **S3** | E0023 を含意の判定にする / `impl.ensures ⇒ trait.ensures` の検査 / stdlib (math・hex・base64・`Vec` の長さ) に `ensures` を足して証明する | S0 が安定して動いている |
| **S4** | `compiler_lower` の書き換え規則と、バックエンド間で割れやすい演算の意味の検証 (開発用) | S0 の符号化 (BV の演算表) を共有できること |

## 9. 未決の判断点

1. **refuted を警告にするかエラーにするか。** 再実行で確かめるので誤報は
   原理的に無いが、未知の値の扱いが粗いと「その入力は実際には来ない」
   反例が出る (例: 呼び出し元が 1 つしかなく、そこでは成り立つ)。
   modular な検証ではこれは正しい報告だが、利用者には煩い可能性がある。
   S0 で stdlib と example に掛けて件数を見てから決める
2. **ループ不変条件の構文。** 無いとループを含む body の `ensures` は
   ほぼ証明できない。`while cond invariant e { }` のような節を足すか、
   S0 では「ループを含む body の `ensures` は unknown」と割り切るか。
   足すなら `docs/language.md` と `--check` (不変条件も検査する) に波及する
3. **既定で走らせるか。** `toy check` / `toy hook` / LSP に入れると LLM の
   ループで反例がすぐ返るが、ソルバの時間が毎回掛かる。S0 は
   `toy verify` だけにし、結果のキャッシュ (クエリのハッシュ + ソルバの
   バージョン) ができてから `check` に入れるか決める
4. **契約の中だけの wrap しない算術。** `isqrt_u64` の上限のように、
   契約の式が wrap で偽になる場合がある。ソルバ内では幅を広げて考えられる
   が、同じ式を実行時の契約検査 (3 バックエンド) でも同じ意味で評価
   できなければならない。`u128` 相当の型を契約にだけ持ち込むかどうか
5. **打ち切りの単位。** wall time ではなくソルバの手数 (z3 の `rlimit`) で
   打ち切り、乱数の種を固定する。これでも**ソルバのバージョンが変われば
   結果は変わりうる**ので、バージョンをどこまで固定するか
   (`toy version` で警告するだけか、既知のバージョン以外を拒否するか)

## 10. 契約以外の用途

§1〜§9 は契約を中心にした。S0 の符号化 (§4) は契約が無くても
「この式はこの条件のもとで成り立つか」に答えられるので、他にも使える。

### 10.1 原則 — 合否をソルバに依存させない

**プログラムが型検査を通るかどうかを、ソルバの答えで決めない。**
ソルバの答えはバージョンと打ち切り (§9 の未決 5) で揺れるので、
E0014 (所有) や E0022 (リージョン) の判定に使うと、同じソースが環境に
よって通ったり落ちたりする。使い道は次の 4 つに限る。どれも
「証明できなければ今の挙動のまま」になる:

| 種類 | 証明できなかったとき |
|---|---|
| 最適化 | 消さずに残す |
| lint・修正提案 | 何も言わない |
| テスト入力の生成 | 乱数の入力に戻る |
| 処理系・stdlib の検証 (開発用) | テストが unknown を報告する |

### 10.2 最適化

- **実行時 drop flag の削除** (MOVE-CONDITIONAL)。分岐の中の移動には
  flag が付く。`if c { take(x) } ... if !c { use(x) }` のように条件が
  相関していて、どの経路でも flag の値が決まっているなら flag は要らない。
  使うのは経路条件の充足可能性だけ。**移動の検査 (E0014) 自体は今のまま**
  で、相関を根拠に「後で読んでよい」と判定し直すことはしない (§10.1)
- **契約なしの境界検査の削除**。GUARD_ELISION の制御フロー版は
  `i < N` の形しか読めない。`arr[2u64 * i + 1u64]` や
  `for i in 0u64..n / 2u64` のような計算された添字も、経路条件から証明
  できれば消せる。`Span` / `Vec` の内側ループの境界検査も同じ。§6 と
  違って根拠は契約ではなく実際に評価される分岐なので、`--release`
  でも健全
- **書き換え規則の探索** (Souper の方式)。IR の短い命令列について、
  等価でより安い列をソルバに探させる。**ビルドのたびには走らせない** —
  オフラインで見つけた規則を lowering に足し、S4 でその規則を証明する。
  候補は narrow 整数と SIMD の lowering

### 10.3 lint と修正提案

LLM のループ ([`LLM_TOOLING.md`](LLM_TOOLING.md)) に効くのはこの節。

- **panic に到達する入力の報告**。契約が無くても、`a / b`・u64 の
  `a - b`・`arr[i]` (RUNTIME-TRAP の 4 種) が trap する入力を具体値で
  示せる。§5 と同じく再実行で確かめてから出す。`never_allocates` と
  対になる **`never_panics`** (「この関数は panic しえない」の静的検査) も
  これで書ける。todo の DEBUG-OBS D4 (panic に到達しえない関数の
  フレームを積まない、2026-08-27 に「作らない」と結論) の判定にも使える
- **`toy fix` の `requires` 提案**。trap しうる演算から、それを安全に
  する最弱の事前条件を求め (`requires b != 0u64`)、machine-applicable な
  提案として出す。提案を当てると呼び出し側に証明の責任が移るので、
  当てた後の `toy verify` で呼び出し点の反例が出る
- **確保サイズの wrap**。`__builtin_heap_alloc(n * size)` の掛け算が
  wrap しうるなら警告する。wrap は意味論として正しいので型エラーには
  できないが、確保サイズに流れ込む wrap はほぼ誤り
- **死んだ分岐・冗長な条件**。`if x > 10u64 { if x < 5u64 { .. } }`
- **match の guard を含む網羅性・到達性**。証明できなければ今どおり
  `_` を要求するので、合否は変わらない (網羅の判定を「証明できたら `_`
  不要」にはしない — §10.1)。lint として「この腕には到達しない」を出す

### 10.4 テスト入力の生成

- **分岐の被覆**。`toy test` で一度も通らなかった分岐について、そこへ
  到達する入力をソルバで作る (concolic testing)。「この腕は未テスト、
  `x = 4294967296` で到達する」と出せる。入力を受け取れるのは引数を
  持つ関数だけなので、`test` ブロックではなく関数単位で報告する
- **バックエンド突き合わせの入力**。`example_consistency` /
  `--all-backends` は固定の入力でしか比べていない。分岐や trap の境界を
  踏む入力を生成して 3 バックエンドで走らせれば、食い違いを見つけやすい。
  narrow 整数の境界と `as` の飽和キャストは乱数では当たりにくい

### 10.5 処理系と stdlib の検証 (開発用)

- **SoA のレイアウト**。`core/std/collections/soa_vec.t` の番地
  `prefix_j * cap + i * stride_j` について、任意の `cap` と `i < cap` で
  列同士が重ならず、確保の範囲を出ないこと (掛け算の wrap を含む) を
  証明する。`soa [T; N]` の列配置と enum の layout (tag + payload) も同じ。
  一度証明すれば済み、unsafe な番地計算の根拠になる
- **`parse::` の文法**。z3 の文字列理論で、`to_u64` の受理集合が仕様
  (10 進のみ・trim しない・`0x` と `_` は不可、`docs/language.md` の
  「Parsing numbers」) と一致し、`Overflow` の判定に漏れが無いことを示す
- **hex / base64 の往復**。長さを区切って `decode(encode(x)) == x` を
  証明する (bounded model checking)
- **`Poller` のフラグ変換**。interest と返るイベントの対応が epoll と
  kqueue で食い違わないこと (EVENT_POLLING の「フラグはマージ済み」)

### 10.6 優先順位

1. **panic に到達する入力の報告と `requires` の提案** (§10.3)。契約を
   書いていないコードにも効き、LLM ループへの効果が一番大きい。S0 の
   符号化をそのまま使えるので、S0 と同時か直後に入れられる
2. **SoA レイアウトの証明** (§10.5)。小さく閉じていて、一度で済む
3. **drop flag の削除** (§10.2)。flag のコストを測ってから

## 11. 実装 — `toy verify` (2026-10-17)

§10.3 の「panic に到達する入力の報告」を最小の形で入れた。§10.6 の
優先順位 1 で、S0 の土台 (ソルバとの対話・符号化・再実行) を兼ねる。

```bash
toy verify [PATH] [--stdlib] [--format=text|json]
```

- **対象**: パッケージ内の自由関数で、引数が全部整数か `bool` のもの
  (再実行に具体値が要るため)。`--stdlib` で stdlib も。method・generic・
  引数なし (`main`) は理由つきで skipped
- **trap 4 種**: 符号なし減算 (全幅)、整数 `/` `%` の 0 除算、符号付き
  `MIN / -1` (`/` と `%`)、固定長配列の添字 (符号付きは `-N <= i < N` が
  合法)。意味は tree-walker と `compiler_lower` の guard に合わせた
- **探索**: 経路を分ける記号実行。`requires` は仮定、`&&` / `||` は
  短絡を経路で表す。ループは書かれうる名前を未知にして本体を 1 回、
  呼び出しの戻り値・シフト・フィールド・float は未知の値
- **報告**: z3 の `sat` を tree-walker で再実行し、RUNTIME-TRAP の文言で
  止まったものだけを E0051 (警告) として出す。user の `panic` は除く。
  候補が再実行で否定されたら別の入力を 3 回まで求める。trap が見つかれば
  exit 1
- **置き場所**: `interpreter/src/verify/` (`mod.rs` が符号化と報告、
  `solver.rs` が z3 との対話)。再実行に tree-walker
  (`execute_function_with_values_shared`) が要るので、§4 で想定した
  独立 crate ではなく `toy query` と同じく interpreter に置いた
- **テスト**: `toy/tests/verify.rs`。z3 が無ければ skip する
  (ソルバ不在のエラー文言だけは常に検査)

**実測** (release の `toy`、z3 5.3.1): stdlib 込みで 256 関数中 82 を
解析、trap の可能性がある箇所 102 のうち 86 を安全と証明、24 件の候補を
再実行で棄却、**0.1 秒**。stdlib では `math.t` の `div_floor_i64` /
`mod_floor_i64` が `b = 0` と `MIN / -1` で trap すると出た (言語の `/`
`%` を引き継いでいるが、`requires` で断っていない)。

**残り**: method (レシーバの具体値の作り方は `--check` の
`instantiate_receiver` が使える)、呼び出しを callee の `ensures` で
要約する (§4)、`toy fix` の `requires` 提案 (§10.3)、LSP / `toy check`
への組み込み (§9 の未決 3)。
