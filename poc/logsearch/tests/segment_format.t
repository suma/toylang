# STORAGE_FORMAT.md §3 — `.seg` の形が黙って変わらないこと。
#
# ROADMAP §4 の「形式のバージョニング」は「凍結したら既存データを
# 読めなくする変更は入れない」と言っている。これは**バイト列を書き
# 留めるまで検査ではない**。2026-09-17 に索引の中身が 2 回変わった
# (`proto` の語を足した、重複 posting を落とした) が、それを知らせる
# テストは 1 つも無かった — 読めなくなったかどうかは誰も見ていない。
#
# ここは 2 つのことをする:
#
#   1. **ゴールデン** — 小さな合成ログから作った 1 セグメントを
#      バイト単位で固定する。変えたなら `--bless` で意図を示す
#   2. **読み側の約束** — セクション表・フレーム表・選択読み・
#      壊れたブロックの拒否。ゴールデンは「変わった」と言うだけで
#      「何が壊れた」とは言わないので、意味の側も別に押さえる
#
# 素材は合成で、アドレスはプライベート帯だけ (CLAUDE.md)。

fn line(text: str, out: &mut String) {
    out.push_str(text)
    out.push(10u8)
}

# ゴールデン用の素材は**小さく、全部の節を踏む**: HTTP 行 (語彙と
# リンク)、syslog 行 (host / tag)、ラベル行、日付の無い行。
fn small_fixture() -> String {
    var s = String::new()
    line(r#"10.0.0.1 - - [03/Sep/2026:12:00:01 +0000] "GET /a HTTP/1.1" 200 12 "-" "curl/8.0""#, &mut s)
    line(r#"10.0.0.2 - - [03/Sep/2026:12:00:02 +0000] "POST /b HTTP/1.0" 404 7 "-" "MJ12bot/1.4""#, &mut s)
    line("2026-09-03T12:00:03Z web01 sshd[101]: Accepted publickey for deploy", &mut s)
    line("2026-09-03T12:00:04Z host=web02 app=api level=error request timed out", &mut s)
    line("a line with no date at all", &mut s)
    s
}

fn joined(a: str, b: str) -> String {
    val head = String::from_str(a)
    val tail = String::from_str(b)
    val out = head.concat(&tail)
    out
}

fn write_text(path: &String, body: &String) {
    val wrote = io::write_file(path.to_str(), body.to_str())
    if val Result::Err(e) = wrote { panic("fixture: cannot write {path.to_str()}: {e}") }
}

# `stem.log` を書き、`stem.seg` に 1 セグメントとして畳む。
fn build_segment(stem: str, body: &String) -> String {
    val log = joined(stem, ".log")
    write_text(&log, body)

    # The window has to hold the whole fixture: `load` fills it once,
    # and a smaller buffer quietly archives only the first lines (the
    # multi-frame fixture came out as one frame that way).
    var reader = LogReader::with_capacity(2097152u64)
    var rec = ParsedLine::new()
    var w = ArchiveWriter::new()
    val crc = Crc32::new()

    if val Result::Err(e) = reader.load(log.to_str()) { panic("fixture: cannot read back {log.to_str()}: {e}") }
    while val Option::Some(l) = reader.next_line() {
        if l.len > 0u64 {
            if val Option::Some(sp) = reader.span() {
                record::parse_line(sp, l, &mut rec)
                w.add(sp, l, &rec)
            }
        }
    }
    if val Result::Err(e) = w.finish(stem, 7u64, &crc) { panic("fixture: cannot write segment: {e}") }
    val seg = joined(stem, ".seg")
    seg
}

# ファイル全体を読む。ゴールデンと、バイトを 1 つ壊す検査に使う。
fn slurp_file(path: &String, out: &mut ByteWriter) -> u64 {
    val sized = fs::file_size(path.to_str())
    val n: u64 = match sized {
        Result::Ok(v) => v,
        Result::Err(e) => { panic("cannot size {path.to_str()}: {e}") }
    }
    out.clear()
    out.reserve(n)
    val room = out.room()
    val window: Span<u8> = match room {
        Option::Some(s) => s,
        Option::None => { panic("cannot hold {n} bytes") }
    }
    val got = io::read_file_into(path.to_str(), window)
    val read: u64 = match got {
        Result::Ok(v) => v,
        Result::Err(e) => { panic("cannot read {path.to_str()}: {e}") }
    }
    out.set_len(read)
    read
}

fn span_of(w: &ByteWriter) -> Span<u8> {
    val sp = w.span()
    match sp {
        Option::Some(s) => s,
        Option::None => { panic("span_of: empty writer") }
    }
}

# ---------------------------------------------------------------------
# 1. ゴールデン

# ここが落ちたときに問うべきは「意図した形式変更か」である。意図した
# ものなら `toy test poc/logsearch golden --bless`、そうでなければ
# **既存のアーカイブが読めなくなる変更**を入れたということ。
test "a segment's bytes are pinned, header and sections alike" {
    val body = small_fixture()
    val seg = build_segment("build/segment-golden", &body)
    var bytes = ByteWriter::with_capacity(65536u64)
    slurp_file(&seg, &mut bytes)
    assert_golden("tests/golden/segment-v3.seg", span_of(&bytes))
}

# ゴールデンは「動いた」とは言わない。同じセグメントを**読み側から**
# 見て、節がどこに在るかまで確かめる。
test "the pinned segment reads back with every section in place" {
    val body = small_fixture()
    val seg = build_segment("build/segment-head", &body)
    val opened = File::open(seg.to_str())
    match opened {
        Result::Ok(f) => {
            var scratch = ByteWriter::with_capacity(4096u64)
            val h = segfile::head_of(&f, &mut scratch)
            assert(h.ok, "the header should read")
            assert_eq(h.segid, 7u64)
            assert_eq(h.records, 5u64)
            assert(h.has_records(), "records section")
            assert(h.has_terms(), "term section")
            assert(h.has_links(), "link section")
            assert(h.has_objects(), "object section")
            assert(h.has_streams(), "stream section")
            # 節は header の後ろに在り、互いに重ならない。
            assert(h.frames_off >= segfile::DATA_AT, "frames start after the directory")
            assert(h.recs_off >= h.frames_off + h.frames_len, "records follow the frames")
            assert(h.terms_off >= h.recs_off + h.recs_len, "terms follow the records")
            assert(h.strs_off >= h.terms_off + h.terms_len, "streams follow the terms")
            # 時刻の範囲は日付のある 4 行から取り、日付の無い行は動かさない。
            assert(h.ts_min < h.ts_max, "the segment should span time")
            assert_eq(h.n_frames, 1u64)
        }
        Result::Err(e) => { panic("cannot open {seg.to_str()}: {e}") }
    }
}

# 先頭 4 バイトはマジックで、**版が上がれば変わる**。v2 → v3 で
# `LSD2` → `LSD3` にしたときの約束 (STORAGE_FORMAT.md §3)。
test "the magic says which version wrote this" {
    val body = small_fixture()
    val seg = build_segment("build/segment-magic", &body)
    var bytes = ByteWriter::with_capacity(65536u64)
    slurp_file(&seg, &mut bytes)
    val b = span_of(&bytes)
    # The comparison is spelled with `u8` bindings: a bare `'L'` in an
    # `assert_eq` has no type naming it, so it stays `u32`.
    val m0: u8 = 'L'
    val m1: u8 = 'S'
    val m2: u8 = 'D'
    val m3: u8 = '3'
    assert_eq(b.get(0u64), m0)
    assert_eq(b.get(1u64), m1)
    assert_eq(b.get(2u64), m2)
    assert_eq(b.get(3u64), m3)
}

# ---------------------------------------------------------------------
# 2. 読み側の約束

# 256 KiB のフレームを跨ぐ素材。ゴールデンには大きすぎるので、
# ここでだけ作る。
fn big_fixture() -> String {
    var s = String::new()
    var i = 0u64
    while i < 9000u64 {
        val ip = 1u64 + i % 200u64
        val path = i % 37u64
        line("10.0.0.{ip} - - [03/Sep/2026:12:00:01 +0000] \"GET /p{path} HTTP/1.1\" 200 {i} \"-\" \"curl/8.0\"", &mut s)
        i = i + 1u64
    }
    s
}

test "the frame table describes the frames that are there" {
    val body = big_fixture()
    val seg = build_segment("build/segment-frames", &body)
    val crc = Crc32::new()
    val opened = File::open(seg.to_str())
    match opened {
        Result::Ok(f) => {
            var scratch = ByteWriter::with_capacity(65536u64)
            val h = segfile::head_of(&f, &mut scratch)
            assert(h.ok, "header")
            assert(h.n_frames > 1u64, "the fixture should need more than one frame")

            var starts: Vec<u64> = Vec::new()
            var lens: Vec<u64> = Vec::new()
            assert(segfile::frame_extents(&f, &h, &mut scratch, &mut starts, &mut lens),
                   "the frame table should read")
            assert_eq(starts.size(), h.n_frames)
            assert_eq(lens.size(), h.n_frames)
            # 各フレームの raw 長を足すと arena になる。**足りない**形は
            # レコードの番地が全部ずれるので、ここが最初に気づく場所。
            var total = 0u64
            var i = 0u64
            while i < lens.size() {
                val l: u64 = lens.get(i)
                total = total + l
                i = i + 1u64
            }
            assert_eq(total, h.arena_bytes)
        }
        Result::Err(e) => { panic("cannot open {seg.to_str()}: {e}") }
    }
}

# 選択読みは**要らないフレームを読まない**が、arena の形は変えない
# (STORAGE_FORMAT.md §6)。要ったフレームの中身は全展開と 1 バイトも
# 違わない — 違えば、その番地のレコードが別の行になる。
test "expanding one frame gives that frame's bytes and keeps the shape" {
    val body = big_fixture()
    val seg = build_segment("build/segment-selected", &body)
    val crc = Crc32::new()
    val opened = File::open(seg.to_str())
    match opened {
        Result::Ok(f) => {
            var scratch = ByteWriter::with_capacity(65536u64)
            val h = segfile::head_of(&f, &mut scratch)
            var starts: Vec<u64> = Vec::new()
            var lens: Vec<u64> = Vec::new()
            assert(segfile::frame_extents(&f, &h, &mut scratch, &mut starts, &mut lens), "frame table")

            var raw = ByteWriter::with_capacity(524288u64)
            var all = ByteWriter::with_capacity(h.arena_bytes + 65536u64)
            assert(segfile::expand_all(&f, &h, &crc, &mut raw, &mut all), "expand_all")
            assert_eq(all.len(), h.arena_bytes)

            # 2 本目だけ要る、と言う。
            var need: Vec<u8> = Vec::new()
            var i = 0u64
            while i < h.n_frames {
                if i == 1u64 { need.push(1u8) } else { need.push(0u8) }
                i = i + 1u64
            }
            var some = ByteWriter::with_capacity(h.arena_bytes + 65536u64)
            assert(segfile::expand_selected(&f, &h, &crc, &mut raw, &mut some, &need), "expand_selected")
            assert_eq(some.len(), h.arena_bytes)

            val at: u64 = starts.get(1u64)
            val len: u64 = lens.get(1u64)
            val a = span_of(&all)
            val b = span_of(&some)
            var k = 0u64
            var same = true
            while k < len && same {
                val x: u8 = a.get(at + k)
                val y: u8 = b.get(at + k)
                same = x == y
                if !same { panic("frame 1 differs at byte {k} of {len}") }
                k = k + 1u64
            }
            assert(same, "the needed frame should match the full expansion")

            # `need` が短ければ残りは全部展開する (degrade to expand_all)。
            var short_need: Vec<u8> = Vec::new()
            short_need.push(0u8)
            var rest = ByteWriter::with_capacity(h.arena_bytes + 65536u64)
            assert(segfile::expand_selected(&f, &h, &crc, &mut raw, &mut rest, &short_need), "short need")
            assert_eq(rest.len(), h.arena_bytes)
        }
        Result::Err(e) => { panic("cannot open {seg.to_str()}: {e}") }
    }
}

# 1 バイト書き換えたセグメントは**読めないと言う**。CRC を持っている
# のは、黙って別のレコードを返さないためである。
test "a flipped byte in a block is caught, not decoded" {
    val body = small_fixture()
    val seg = build_segment("build/segment-crc", &body)
    val crc = Crc32::new()
    var bytes = ByteWriter::with_capacity(65536u64)
    slurp_file(&seg, &mut bytes)

    # レコード表の途中を 1 ビット反転する。
    val opened = File::open(seg.to_str())
    var recs_at = 0u64
    match opened {
        Result::Ok(f) => {
            var scratch = ByteWriter::with_capacity(4096u64)
            val h = segfile::head_of(&f, &mut scratch)
            recs_at = h.recs_off + h.recs_len / 2u64
        }
        Result::Err(e) => { panic("cannot open {seg.to_str()}: {e}") }
    }
    # `ByteWriter` は途中の 1 バイトを書き換える口を持たないので、
    # 1 バイトだけ違う写しを作る。
    var flipped = ByteWriter::with_capacity(bytes.len() + 16u64)
    var i = 0u64
    while i < bytes.len() {
        val b = bytes.byte_at(i)
        if i == recs_at { flipped.put_u8(b ^ 1u8) } else { flipped.put_u8(b) }
        i = i + 1u64
    }
    val broken = String::from_str("build/segment-crc-broken.seg")
    val wrote = io::write_file_bytes(broken.to_str(), span_of(&flipped))
    if val Result::Err(e) = wrote { panic("cannot write the broken copy: {e}") }

    val reopened = File::open(broken.to_str())
    match reopened {
        Result::Ok(f) => {
            var scratch = ByteWriter::with_capacity(4096u64)
            val h = segfile::head_of(&f, &mut scratch)
            assert(h.ok, "the header itself is still intact")
            var raw = ByteWriter::with_capacity(65536u64)
            var out = ByteWriter::with_capacity(65536u64)
            assert(!segfile::load_block(&f, h.recs_off, h.recs_len, &crc, &mut raw, &mut out),
                   "a corrupt record table should be refused")
        }
        Result::Err(e) => { panic("cannot open the broken copy: {e}") }
    }
}

# 途中で切れたファイルはヘッダの段で止まる。
test "a truncated segment is not a segment" {
    val body = small_fixture()
    val seg = build_segment("build/segment-short", &body)
    var bytes = ByteWriter::with_capacity(65536u64)
    slurp_file(&seg, &mut bytes)
    bytes.truncate(segfile::HEAD_BYTES / 2u64)
    val short = String::from_str("build/segment-short-cut.seg")
    val wrote = io::write_file_bytes(short.to_str(), span_of(&bytes))
    if val Result::Err(e) = wrote { panic("cannot write the short copy: {e}") }
    val opened = File::open(short.to_str())
    match opened {
        Result::Ok(f) => {
            var scratch = ByteWriter::with_capacity(4096u64)
            val h = segfile::head_of(&f, &mut scratch)
            assert(!h.ok, "half a header should not read as a segment")
        }
        Result::Err(e) => { panic("cannot open the short copy: {e}") }
    }
}

# ---------------------------------------------------------------------
# 壊れたセグメントを読んでも落ちない (2026-11-11)
#
# ブロックの中身は展開後に CRC で照合されるが、ヘッダ・ディレクトリ・
# フレームの見出し・レコード表 (検索の経路) は照合されずに使われる。
# 以前はそこに書かれた長さや位置をそのまま信じていて、範囲外の
# 読み (`Span::get`・`text_of` の `requires`) や、ディレクトリの長さ
# どおりの巨大な確保で止まった。どこを壊しても、読み手は「読めない」
# と答えるか、読めたところまでを返すだけであること。

fn dmg_read_all(seg: &String, base: str) {
    var segs: Vec<String> = Vec::new()
    segs.push(String::from_str(seg.to_str()))
    val crc = Crc32::new()
    var hits: Vec<Hit> = Vec::new()
    var texts: Vec<String> = Vec::new()
    var st = SearchStats::new()
    val q1 = query::parse_query("app=api", 0i64)
    query::search("build", &segs, &q1, &crc, &mut hits, &mut texts, &mut st)
    val q2 = query::parse_query("timed", 0i64)
    query::search("build", &segs, &q2, &crc, &mut hits, &mut texts, &mut st)
    val q3 = query::parse_query("path~/ status=200", 0i64)
    query::search("build", &segs, &q3, &crc, &mut hits, &mut texts, &mut st)
    val t1 = query::tally(&segs, "", false, &crc)
    val t2 = query::tally(&segs, "", true, &crc)
    val t3 = query::tally(&segs, "path:", false, &crc)
    val s1 = query::streams(&segs, &crc)
    val v = archive::verify(base, &crc)
}

test "a segment damaged anywhere is read as damaged, not crashed on" {
    val body = small_fixture()
    val seg = build_segment("build/segment-dmg-src", &body)
    var good = ByteWriter::with_capacity(65536u64)
    val n = slurp_file(&seg, &mut good)
    val src = span_of(&good)
    val out = String::from_str("build/segment-dmg.seg")
    var bad = ByteWriter::with_capacity(n + 8u64)

    # 1 バイトずつ反転する。
    var at: u64 = 0u64
    while at < n {
        bad.clear()
        var i: u64 = 0u64
        while i < n {
            var b: u8 = src.get(i)
            if i == at { b = b ^ 0xFFu8 }
            bad.put_u8(b)
            i = i + 1u64
        }
        val wrote = io::write_file_bytes(out.to_str(), span_of(&bad))
        if val Result::Err(e) = wrote { panic("cannot write the damaged copy: {e}") }
        dmg_read_all(&out, "build/segment-dmg")
        at = at + 1u64
    }

    # 途中で切る。
    var cut: u64 = 1u64
    while cut < n {
        bad.clear()
        var i: u64 = 0u64
        while i < cut {
            bad.put_u8(src.get(i))
            i = i + 1u64
        }
        val wrote = io::write_file_bytes(out.to_str(), span_of(&bad))
        if val Result::Err(e) = wrote { panic("cannot write the cut copy: {e}") }
        dmg_read_all(&out, "build/segment-dmg")
        cut = cut + 7u64
    }
}

# CRC は「書いたときのまま」を言うだけで、中身の数が辻褄の合うことは
# 言わない。作ったファイルなら照合を通る。各デコーダは、自分の区間を
# 越える個数・長さ・位置を名乗る中身を、空 (か読めたところまで) と
# して読むこと。
fn dm_bytes(xs: &Vec<u8>) -> ByteWriter {
    var w = ByteWriter::with_capacity(xs.size() + 8u64)
    var i = 0u64
    while i < xs.size() {
        w.put_u8(xs.get(i))
        i = i + 1u64
    }
    w
}

fn dm_u32(xs: &mut Vec<u8>, v: u64) {
    xs.push((v & 255u64) as u8)
    xs.push(((v >> 8u64) & 255u64) as u8)
    xs.push(((v >> 16u64) & 255u64) as u8)
    xs.push(((v >> 24u64) & 255u64) as u8)
}

test "a term section that claims more than it holds reads as empty" {
    # 40 億語を名乗り、1 語ぶんしか無い。件数で確保してはいけない。
    var a: Vec<u8> = Vec::new()
    dm_u32(&mut a, 4294967295u64)
    a.push(1u8)
    a.push(97u8)
    val wa = dm_bytes(&a)
    val sa = span_of(&wa)
    val k = archive::term_keys(sa, 0u64, wa.len())
    assert_eq(k.names.size(), 0u64)
    val p = archive::terms_with_prefix(sa, 0u64, wa.len(), "a")
    assert_eq(p.names.size(), 0u64)
    val m = archive::terms_matching(sa, 0u64, wa.len(), "a", sa, 0u64, 0u64, false)
    assert_eq(m.hits, 0u64)
    assert(archive::term_spans(sa, wa.len()).size() <= 1u64, "only what is there")
    assert_eq(archive::term_id_of(sa, wa.len(), sa, 1u64), archive::TERM_NONE)

    # 1 語 `a` の長さが区間を越える。
    var b: Vec<u8> = Vec::new()
    dm_u32(&mut b, 1u64)
    b.push(100u8)
    b.push(97u8)
    val wb = dm_bytes(&b)
    val sb = span_of(&wb)
    assert_eq(archive::term_spans(sb, wb.len()).size(), 0u64)
    assert_eq(archive::term_keys(sb, 0u64, wb.len()).names.size(), 0u64)
    val post = archive::term_postings(sb, wb.len(), sb, 1u64)
    assert(!post.found, "a name past the end is not a term")

    # 区間そのものが窓より長いと名乗る。
    assert_eq(archive::term_keys(sb, 0u64, 64u64).names.size(), 0u64)
}

test "postings that point outside the section are not read" {
    # 語 `a` (1 件、posting は blob の 1000 バイト先から 5 バイト)。
    var a: Vec<u8> = Vec::new()
    dm_u32(&mut a, 1u64)
    a.push(1u8)
    a.push(97u8)
    a.push(1u8)
    a.push(0xE8u8)
    a.push(0x07u8)
    a.push(5u8)
    a.push(1u8)
    a.push(3u8)
    val wa = dm_bytes(&a)
    val sa = span_of(&wa)
    val post = archive::term_postings(sa, wa.len(), sa, 1u64)
    assert(!post.found, "a posting list past the end is not one")
    var ords: Vec<u32> = Vec::new()
    archive::decode_postings(sa, 1000u64, 5u64, &mut ords)
    assert_eq(ords.size(), 0u64)
    # 途中で切れた varint は数えない。
    var c: Vec<u8> = Vec::new()
    c.push(3u8)
    c.push(0x80u8)
    val wc = dm_bytes(&c)
    archive::decode_postings(span_of(&wc), 0u64, wc.len(), &mut ords)
    assert_eq(ords.size(), 1u64)
}

test "a link or object table cut short stops where it is cut" {
    # 3 グループを名乗り、1 つ目の途中で切れる。
    var a: Vec<u8> = Vec::new()
    dm_u32(&mut a, 3u64)
    a.push(0u8)
    a.push(100u8)
    a.push(1u8)
    a.push(1u8)
    val wa = dm_bytes(&a)
    var dsts: Vec<u32> = Vec::new()
    var counts: Vec<u32> = Vec::new()
    val found = archive::links_of(span_of(&wa), wa.len(), 0u64, &mut dsts, &mut counts)
    assert_eq(found, 1u64)

    # 時刻つきの語を名乗り、時刻が無い。
    var b: Vec<u8> = Vec::new()
    dm_u32(&mut b, 5u64)
    b.push(1u8)
    val wb = dm_bytes(&b)
    val o = archive::object_span(span_of(&wb), wb.len(), 0u64)
    assert(!o.found, "a span with no time is not one")
}
