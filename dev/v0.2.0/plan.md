# v0.2.0 設計・実装計画

作成・更新：2026-10-31。調査基準：`68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c`（`main`、`v0.1.6-alpha`）。
状態：2026-11-01に実装承認。進捗と検証結果はprogress.mdへ記録する。

## 1. 目的と、今回確定した方針

v0.2.0では、最初のBeta以降の作品を新版で復元できるよう、保存契約と内部実装の境界を整える。v0.1.*からの移行は保証対象外とし、alpha用の移行処理は追加しない。

合意された方針は次のとおり。

- 保存文書が設定・接続・子プラグインの保存状態を所有する。
- 永続IDと、表示順・実行時の配列番号を分ける。
- 文書全体のデータ形式版と、ノード種類ごとのデータ形式版を別々に管理する。
- 各版から次版への変換をつなぎ、保証対象の旧版を読む。
- ノード種類は名前から生成しない固定UUIDで識別する。Rust型名・UI名は変更できる。
- UUIDの登録・廃止は、リポジトリ内の追記専用CSVに記録する。
- 読めない文書は元データを保持し、部分解釈した内容で上書きしない。
- Betaの保存例とDAW公開情報、代表的な音・MIDI出力を固定して検証する。

この計画では、次の具体案を実装の既定案とする。実装上の不成立が分かった場合は、その部分の代案と影響を示して設計へ戻す。

**概算は追加7,500〜14,500行、削除3,000〜5,500行。** 本体だけなら追加4,100〜7,300行、削除2,200〜3,800行程度を見込む。残りはテスト、固定データ、台帳、CI、利用者・開発者向け文書である。行の移動や置換も追加・削除へ数えており、純増量ではない。根拠とファイル別内訳は第9節に記す。

### 1.1 保証するものと、維持対象から分けるもの

| 対象 | v0.2.0での扱い |
| --- | --- |
| 最初のBeta以降の文書 | 新版への後方互換を維持する |
| 文書版／ノード版 | 別管理。製品版から読み方を推測しない |
| DAWのクラスID・既存slot ID・値域 | 維持する。依存更新でも列挙結果を検証 |
| v0.1.*の文書 | 対応外として元データを保持。無言で新規patchへ置換しない |
| 未来版の文書・未知ノード | 内側の元保存データを保持。編集・実行を停止 |
| 第三者プラグイン | 参照・chunkの保持と復元処理を保証。第三者自身の版変更による出音までは保証しない |
| Rust API・CLI・IR | 引き続き変更可能。今回の契約のために外部ソース互換層は追加しない |
| macOS対応、instance上限撤廃、新DSP機能 | 今回の必須作業に含めない |
| 未知部分を保ったまま編集する機能、外部ノードの動的登録 | 今回は作らない |

全体構造は、製品文書、engineの編集Graph、コンパイル後のProgramという既存の分担を利用する。メモリ上にGraphを二組持つこと、全29ノードの設定型を一律に複製することは要件にしない。

## 2. 保存形式は、共通の文書と版付きノードデータに分ける

### 2.1 共通の保存レコード

型名は実装時の候補、フィールドと責務は計画上の契約案である。

```text
ProjectData
  version: u32
  written_by: String
  settings: { sub_block, param_resolution }
  slots: [SavedSlot]
  graph:
    nodes: [NodeRecord]
    links: [Link]
    next_node_id: u32

NodeRecord
  id: NodeId
  pos: [f32; 2]
  always_on: bool
  type_uuid: NodeTypeId
  data_version: u32
  data: JSON object
```

最初のBetaの文書版は2とし、現行alphaの `version: 1` と区別する。各ノードのdata_versionは1から始める。文書共通構造・共通設定の意味を変える場合は文書版を進め、ノード内で完結するdataの構造・単位・意味の変更では、その種類の版だけを進める。

新しいノード種類を追加しても共通構造が同じなら、文書版を上げる必要はない。旧readerは未知UUIDを検出して保持状態へ移る。同様に、既知UUIDの未来data_versionも、製品版の大小に関係なく保持対象になる。

NodeIdは文書内の個体、NodeTypeIdは種類、PortKeyはその個体の端点を識別する。UUIDをNodeIdや各ポートに一律導入しない。IDの重複・採番値の不整合・変換時の整数切り詰めは、受理または解決の段階でエラーにする。

nice-plugの外側stateと `wrapper-state` キーは維持する。32個のスロット実値は外側のparameterとして保存し、内側文書に複製しない。

### 2.2 Pluginノードの保存payloadは製品側が所有する

保存時は、Pluginノードのdataに、子のidentity、path_hint、display_name、最後に保存したchunk、ports設定をまとめる。現行の外置き `sub_plugins` と永続化したruntime instance番号は廃止する。

```text
PluginDataV1
  reference: { format, plugin_id, path_hint, display_name }
  state: Base64 string | null
  ports: 保存する入出力・parameter行・選択情報
```

engineのPluginはネイティブの形式やchunkを扱わない。製品がNodeIdからruntime instance番号を解決し、compile環境へ渡す。

メモリ上では、非公開のDocumentがGraphとNodeIdで引く子情報を所有してよい。エンコード時にPluginレコードへ結合する。ただし、結合対象が見つからない場合に項目を省略するAPIにはしない。追加・削除・置換をDocumentの操作へ限定し、1対1の所有を維持する。

PluginのUUID定数はengineのPlugin定義に置き、**完全なPlugin payloadのdata_version・codecは製品側だけが所有する**。通常の28種類はengineのcodecへ委譲する。製品codecとengine codecの版を同じPlugin payload内で二重管理しない。

現在のVST3 child chunkの長さ付き包み形式とCLAPのopaque bytesは、v0.2.0では変えない。将来変更する場合はPluginDataの移行から扱う。第三者が定義したchunk内部の変換は行わない。

### 2.3 初版payloadを厳格に定義する

初版Betaでは、次の整理を行う。

- 各ノードの保存名、ネストした型、enumの綴りをcodec内で明示する。
- 必須と決めた項目は保存時に必ず書く。新規作成値と、旧版の欠落項目の意味を混同しない。
- Switchのalpha用off/on/threshold readerを外し、初版の行構造だけを受け入れる。
- MidiTremolo／AudioTremoloのflattenを明示的な `keys: {...}` へ変え、親と子の項目をそれぞれ検査する。
- NoteInも共通NodeRecordと空object `{}` で表し、文字列だけの特例をなくす。
- 未知UUID、未来版、既知版の不正payloadをUnknownノードへ変換せず、製品readerへエラーを返す。
- 内部Rust型の変更だけで、保存名を変更しない。保存時のノード種類名はUUIDである。

同形の設定structは初版codec内で再利用できる。将来その型を変える際に、そのノードへ旧版専用のWire型を残す。実行用Node traitへJSONや移行の責務を足さず、保存用の非公開処理へ局在させる。

objectの重複キーは、Valueへ変換した後では失われ得る。最初のJSON読み込みで重複キーを検出して拒否する。未知項目の検査と重複キーの検査を同じものとして扱わない。

## 3. ノードのUUIDと追記専用CSV

### 3.1 コードに固定する情報

各ノードが固定UUIDと現行data_version、reader、encoder、隣接移行を持つ。中央は静的な一覧と振り分けを持つ。動的登録、ロード時のUUID生成、UUIDを名前から導出する処理は追加しない。

UUIDの読み書きには、Cargo.lockに存在するuuidクレートを直接依存として利用する。公開するNodeTypeIdは用途を区別する型とし、メモリ上の表現とJSONの文字列表現を分ける。保存表現は小文字・ハイフン付きの標準形に統一する。

29種類のUUIDの実値はM1で一度発行し、コードと台帳へ登録する。計画書では仮の値を本番IDとして確定しない。

### 3.2 台帳の形式

新規の `../../compatibility/node-type-ids.csv` を、次の2列に限定する。

```csv
event,uuid
register,aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa
register,bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb
retire,aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa
```

上は説明用の値であり、本番に登録するUUIDではない。現在のノード名を台帳に持たせず、名前変更による台帳編集を不要にする。

UTF-8・BOMなし・LF・最終改行ありとし、行順の変更、整形し直し、既存行の訂正は通常操作として認めない。固定2列なので、引用符や任意の自由記述を扱う汎用CSV機能は必要ない。

### 3.3 CIで検査すること

`cargo xtask check-node-ids --base <commit>` を追加する。

1. 指定されたbase commitと台帳をGitから読む。比較元が取得できない場合は失敗させる。
2. baseに台帳がある場合、現行ファイルがbaseの全byte列で始まることを確認する。続きだけが追記可能。
3. baseに台帳がない初回導入だけ、新規作成として検査する。
4. 全行を先頭から処理し、registerはUUIDごとに一度、retireは登録済み・未廃止のUUIDに一度だけ許可する。
5. 不正なevent、非正規UUID、空行・余分な列など、規約外の表現を拒否する。

PRでは対象ブランチのbase SHA、mainへのpushではそのpushのbefore SHAを比較元に使う。現行HEADやPR内の別コピーを比較元にしない。必要なcommitを取得できるcheckout設定をCIへ追加する。

複数PRの追記が競合した場合は、マージ先の既存行をその順序で残し、自分の追加行を末尾へ移す。台帳全体の並べ替えで競合を解決しない。

コードとの整合は、コンパイルしたノードmetadataを使うテストで確認する。

- 新規作成可能な種類のUUIDは、台帳上activeである。
- 台帳上activeなUUIDには、コードの対応がある。
- retiredなUUIDを新規作成用に登録しない。
- retiredなUUIDの互換reader・移行は残せる。公開済みfixtureに出現するUUIDには復元経路を残す。公開前に取りやめた種類もUUIDを再利用しないが、互換readerは不要。台帳active集合と「コード中の全UUID」の単純一致にはしない。
- 対応すると宣言した過去のdata_versionから、現行版まで移行段が欠けていない。
- 現行UUIDの重複がない。

過去のIDをそのまま別の意味へ実装し直したかどうかは、このCSVだけでは判断できない。各公開版のfixtureと動作テスト、レビューで確認する。checker自体の改変を防ぐ仕組みとしては、通常のコードレビューとCI運用を用いる。

## 4. 隣接版の移行を、文書とノードで分担する

### 4.1 基本の実行順

```text
原文を保管
→ 入力された文書版の構造を検査
→ 文書版 n→n+1 を、対応する共通形式まで適用
→ 各ノードのUUIDとdata_versionを確認
→ その入力版の厳格readerで読む
→ ノード版 n→n+1 を現行版まで適用
→ 文書の参照・ID・保存契約を検証
→ Editableへ移す
→ 子のロードとコンパイル
```

文書共通の移行は、通常、ノードdataを不透明なまま運ぶ。ノードの移行は、通常、自分のpayloadだけを変換する。移行は保存データから決まり、インストール済みプラグイン、OS設定、現在のUI既定値に依存しない。

失敗時には、途中の変換結果を保存しない。元の文字列と理由をRetainedへ残す。公開済みの旧readerと変換は、その版をサポートする限り残す。

初版には移行段は存在しない。文書版2、ノード版1を初期値とし、productionに架空の旧Beta版や変換を作らない。連鎖の順序・欠落・失敗はテスト専用の3段codecで検証する。

### 4.2 接続や複数ノードに影響する変更

ポートの意味が同じならPortKeyを維持し、移行で配線を変えない。キーを変更する必要がある場合は、ノード側が対応を定義し、文書側がリンクを含めて一括で適用する。

共通設定をノードへ移す、1ノードを複数へ分割する、ノード種類を置き換える変更は、payloadだけの変換として扱わない。その変更専用の文書移行が、必要なノード版、処理順、参照の置換を明示する。

横断移行がpayloadを読む場合は、対象ノードを指定した入力版のreaderで先に検証し、必要な版までノード移行を行ってからpayloadと参照を一括変換する。変換後のUUID・版・参照も検証する。共通構造だけの移行を先に行える基本経路と、この例外を混同しない。

基本は隣接変換の連鎖であり、全版ペアの直接変換表は作らない。ただし、文書とノードの組合せが無条件にすべて有効になるとは扱わない。横断変更のあるfixtureで、その依存関係を検証する。v0.2.0時点では汎用の移行依存グラフ実行器までは作らない。

### 4.3 データの移行と、音の互換性

単位変更、既定値変更、parameter写像変更は、JSONの形が同じでも契約変更に含める。等価変換できるものは変換し、表現できない旧意味は旧アルゴリズムや別の選択肢として残す必要がある。番号を上げただけで互換とはしない。

全履歴のエンジンを保持する方式は採らない。必要が生じたノードや意味だけを対象にし、バグ修正による出音の変化は、影響するfixtureとrelease noteを添えて判断する。

## 5. 保存グラフは安定キー、コンパイル後はローカル番号

### 5.1 具体的な端点型

```text
RowId(u32)

PortKey =
  Fixed(u16)
  Row { id: RowId, role: u16 }

Endpoint { node: NodeId, port: PortKey }
Link { from: Endpoint, to: Endpoint }
```

roleの定数は各ノードが定義する。同じ番号を入力と出力に使ってよく、方向はLinkのfrom/toやUIの方向で区別する。グラフコアへ全ノードの意味を列挙したenumを置かない。

保存上のPortKeyは `{"fixed": 0}` または `{"row": {"id": 7, "role": 1}}` の形に固定し、Rust enumの名前から独立させる。

Portにkeyを持たせ、列挙順はUI配置・コンパイル配置として扱う。RowIdはノード内で採番し、削除したIDを再利用しない。IDと値は同じ行レコードへ置き、既存配列の隣にrow_idsだけを増やす方式は避ける。

各動的ノードのpayloadにnext_row_idを保存し、削除後の保存・再読込でも採番の到達値を維持する。残っている行の最大IDから再計算しない。復元時は全現存RowIdより大きいことを検証し、採番はchecked_addを使って枯渇時の追加を拒否する。NodeIdの採番も同じ規則とする。

### 5.2 動的な行構造を変える7種類

| 種類 | 保存・編集モデル | 操作の規則 |
| --- | --- | --- |
| Mix | `MixRow { id, gain }` | audio/gainの2ポートが同じRowIdを共有。行削除で両方の接続を削除 |
| Switch | 固定のcontrol/out、先頭値、`Case { id, value, threshold }` | 閾値・値・IDを一体化。残存する行を再採番しない |
| KeySwitch | `KeyRow { id, key }` | 鍵盤番号を変えても出力IDは同じ |
| KeyParam | `ValueRow { id, key, value }` | 値入力は行ID、param/notes出力は固定キー |
| KeySplit | 帯域IDを持つモデル | split点ではなく帯域を識別。削除後の統合先IDを残す |
| NoteMerge | 入力ごとのRowId | inputs数から配列へ。残存入力を再採番しない |
| Plugin | parameter行、選択出力行、発見した入力busにローカルID | 行IDとnative ParamId/bus参照を分離 |

KeySplitは現行の削除規則を維持する。出力削除時は上隣の帯域へ統合し、先頭だけは下隣へ統合する。先頭帯域を削除した場合は次の帯域IDを昇格させる。消すのは削除対象のリンクだけであり、統合先のIDとリンクは維持する。

残る22種類は、主に固定PortKeyの宣言追加で対応する。Tremoloのrowsは外部ポート数を変えないため、RowIdを追加しない。

### 5.3 Graph操作と未解決リンク

ノードの行削除とリンクの削除をGraphの操作で完結させる。UIが先にノードを書き換え、後から別APIで番号補正する二段階の契約をなくす。

metadataの再発見は削除操作にしない。利用不能な端点もLinkも保存し、解決結果だけを変更する。現行の番号補正用pending_linksは、通常のstable Linkと派生診断へ置き換える。

```text
Resolution
  runnable_links
  unresolved: { graph_revision, link_index, reason }[]

reason:
  MissingNode / MissingPort / UnavailableTarget / TypeMismatch
```

link_indexは、そのGraph revisionの中だけで有効な診断用番号であり、永続LinkIdは追加しない。

文書版・payload・ID重複など解釈が一意に決まらない入力はRetainedへ移す。既知形式として解釈できる接続の未解決や型不一致は診断として残し、Editableの文書を削除・正規化しない。受理時の参照検証は、この区別に従ってエラーと診断を返す。

実行方針は、欠落した子・バスへの経路は無効化して通知し、それ以外の実行可能な経路を使う。型不一致や一意性違反など、グラフ全体のコンパイル失敗は現在と同様に扱う。ただし、新文書へ切り替えた後に旧文書の音を流さない。どちらの場合も保存Graphをpruneしない。

nativeバスの参照は、v0.2.0本体では現在のbackendが提供する方向・種別・番号を基準とする。検出した不整合は未解決とし、別の番号へ推測で接続しない。同じ番号の意味を第三者が変えたことまでは検出できない。CLAPのnative port IDを共通APIへ追加する変更は、第9節の別枠とする。

### 5.4 compile呼び出しの冒頭で解決する

新しい `../../crates/audio-graph-engine/src/compile/resolve.rs` に非保存のResolvedGraphを置き、compile呼び出しの冒頭で次を行う。

1. 各ノードの現在のPort一覧を一度取得する。
2. keyの重複と接続を確認する。
3. PortKeyを現在のローカル番号へ変換する。
4. 製品から渡されたNodeId→runtime instance対応を参照する。
5. 既存のnote/parameter/audioの各コンパイル処理へ渡す。

ResolvedGraphは実行対象のノード集合も作り、runtime instanceを解決できない子を診断付きで除外する。always_onの子でも仮のindex 0を割り当てず、他の正常経路は実行できるようにする。保存側のノードとリンクは残す。

ノード設定は借用し、Graph全体をコピーしない。既存のCxが使うu8入力番号と、IRのregister/buffer/lane番号は維持できる。u8に収まらないポート数は明示的に拒否し、castで切り詰めない。

live socket表示は、コンパイル内部で得たローカル番号を、Programの公開メタデータを作る段階でPortKeyへ戻す。既存のpublication世代との対応は維持する。オーディオスレッドにはキー検索・採番・JSON処理を持ち込まない。

NodeIdとRowIdは文書内だけで一意なので、UIの識別には文書epochも含める。epoch変更時はlive mapを無効化し、drag・選択等の操作状態を破棄する。同じ端点ID・register配置の別文書でも、旧値や操作を引き継がない。

## 6. DocumentとSubHostの所有を分ける

### 6.1 製品文書の状態と操作

```text
DocumentState =
  Editable(Document)
  Retained { original, reason }

Document
  Graph
  保存用Slot/Binding
  Pluginノードの保存情報
  実行設定
  文書epochとmutation revision
```

Document内部は非公開とし、追加・削除・置換・設定編集・snapshot反映で不変条件を維持する。単に全フィールドをpubにして更新通知を呼び出し側へ要求する形にはしない。

別文書・presetへの置換はepoch、同じ文書の保存内容の変更はrevisionで区別する。現在のUI更新用generationをこの用途へ流用しない。

Retainedではcompile、子ロード、capture、通常編集、自動的な所有者整理を止める。正常な文書のロードまたは明示的な新規置換だけで解除する。既知形式の編集中グラフや子欠落は、解釈不能と区別してEditableに残せる。

### 6.2 子の復元とcapture

製品側のchildren処理が、NodeId→runtime InstanceIdの対応を管理する。保存BindingはNodeId・PluginIdentity(format,id)・ParamIdを持ち、実行時だけinstance番号へ解決する。別の子への置換で、偶然同じParamIdを持つ機能へ接続しない。

SubHostからは永続的な `saved` 表と文書全体のsave/load/retry責務を外す。SubHostは単一子のロード、stateの取得・適用、metadata、processor寿命を扱い、成功・失敗を返す。

復元は、identityを確認してロードし、保存chunkを適用した後に、その子をcapture可能とする。新規作成・明示置換は別の正当な初期化経路として扱う。chunk適用に失敗した子の初期stateを、文書の正本へ保存しない。

capture結果は、文書epoch・revision・NodeId・runtime InstanceIdを照合して反映する。同じnativeインスタンスへ別chunkを適用した場合もrevisionを進める。置換前の子や古い文書から遅れて届いた結果を採用しない。

複数の子は同じ基準epoch/revisionで要求を作り、採用可能な結果をまとめて反映してrevisionを一度だけ進める。子ごとの反映でrevisionを進め、後続の結果をすべてstaleと判定する処理にしない。

### 6.3 lockとthreadの規約

処理は「Documentから要求を取得→lock解放→main側でnative呼出→main borrow解放→Documentへ照合して反映」の順にする。nativeコードの呼出中にDocument lockを保持しない。

main/patch/audioを同時保持しない規約を維持する。現行のpublish_viewとfree_graph_instance呼出にある同時取得は、今回の対応表導入と一緒に順次snapshotへ直す。audio側のsuspend、required_publication、ProgramPublisherは再利用する。

新しい全体lockは作らない。保存・移行・型ID探索は非audio側で完結させる。

## 7. DAWの保存直前に最新stateを取得できるかを先に確かめる

### 7.1 現行実装から分かった制約

nice-plug 0.4.2には製品向けの保存前hookがなく、保存は `serialize_json → Params::serialize_fields → PersistentField::map` へ進む。現行PersistedState::mapは保持済みStringを読むだけである。filter_stateは読み込み前のhookであり、この問題の解決には使えない。

CLAPのsaveはmain-thread、VST3のgetStateはUI-threadの契約だが、map自体にはnative owner threadへの転送機構がない。GUIからのstate取得も同じ経路を使える。[CLAP state仕様](https://raw.githubusercontent.com/free-audio/clap/main/include/clap/ext/state.h)・[VST3 getState](https://steinbergmedia.github.io/vst3_doc/vstinterfaces/classSteinberg_1_1Vst_1_1IComponent.html)

### 7.2 M0で検証する既定案

PersistedStateのmapから保存用captureへ接続し、owner thread・非再入時だけnative stateを取得する。それ以外は確定済みcacheを返す。循環所有を作らない弱参照等の接続を一か所に限定し、文字列のread lockを取る前にcaptureする。

setで新しいblobを受領してからactivateで適用するまでの間は、旧Documentをcaptureして入力を上書きしてはいけない。incoming世代と適用済み世代を区別する。Retained時もcaptureを呼ばない。

未適用incomingがある場合はそのblobを返す。capture開始時だけでなく、保存cacheを公開する直前にも受領世代を再照合する。setとcache採用の判定・更新は、同じ永続mailboxの排他区間で行う。この短い区間ではnative呼出をしない。capture途中に新しいblobが届いた場合も、旧cacheで上書きしない。

M0では実際の外側CLAP/VST3の保存callbackから、子の変更直後の保存、editor未作成、非ownerからの取得、再入、preset受領直後、子の保存失敗を確認する。製品側のstore_stateを直接呼ぶだけのテストでは完了にしない。

| 案 | 判断 |
| --- | --- |
| owner限定の同期capture＋非owner/再入時のcache | 既定案。依存を変更せず実証する |
| dirty通知やtickだけでcache更新 | 次善案。即時saveまで最新とは保証できず、常時chunk取得の費用も増える |
| nice-plugへ明示的なsave hookを追加 | M0が不成立の場合の別案。thread・再入・エラー伝達・依存保守を含めて再見積もり |

非ownerの保存でcacheが返る限界は明記する。対応対象DAWの正規saveで最新stateが取れない場合は、Betaの保存保証に関わるためM4へ進む前に方針を決める。外部依存の改修を本体の見積もりに黙って含めない。

## 8. 実装の順序と完了条件

作業はM0〜M6に分ける。各段で動作するcheckoutと検証を保ち、最初のBeta公開はM6まで完了してから行う。中間段階の保存形式をBetaの保証対象として配布しない。

| 段階 | 規模と目的 | 実装内容・依存 | 完了条件・次へ進む条件 |
| --- | --- | --- | --- |
| M0 保存経路の実証 | 小。後続の土台 | 第7節の実save試験。既存fixtureを利用。計画の難点を先に確かめる | 正規saveで最新chunk、非owner/再入で安全な保持、未適用blobを上書きしない。失敗時はcapture方式を再決定 |
| M1 UUIDと台帳 | 小〜中。恒久的な土台 | 29型の定数、metadata、追記専用CSV、base比較checker、compiled metadata整合テスト | 重複・行変更・再register・不正retire・廃止UUIDの新規利用を検出。旧reader残存は許可 |
| M2 文書の所有 | 中。後続の土台 | Document/children、SubHostから保存責務を移す。保存BindingをNodeIdへ。現行serialize経路を最後の切替まで利用可能 | missing/load/save失敗・node削除・置換・instance再利用で正本の保持と削除が区別される。stale snapshotを拒否 |
| M3 安定した接続先 | 大。強く結合した変更 | PortKey、7種の行構造、Graph、ResolvedGraph、UI・live表示・CLI・テストを切替 | 行操作、KeySplit統合、ports消失復帰、runtime並替えでも残る接続先が不変。既存音声・MIDI試験が成功 |
| M4 二層の版付き保存形式 | 中。最終形式へ切替 | M1〜M3の型でcodec、文書版2/node版1、Plugin製品payload、strict reader、Retained、M0のsave接続 | UUID形式で全29種を具体型へ復元。未来版・不正入力は原文保持。alphaの変換はしない。実save往復が成功 |
| M5 Beta基準の固定 | 中。保証の土台 | node/doc fixtures、DAW manifest、失敗系・連鎖移行テスト、履歴fixture不変の検査、docs | 隣接移行と旧fixture→現行の両方を検証できる。未対応データでruntimeへ進まない。全CI成功 |
| M6 受入・版更新 | 小〜中。リリース準備 | package/lock版、README/roadmap、代表DAWで保存・復元・再保存・再起動。bundleとrelease gate確認 | 対応対象のDAW・OSを記録し、未確認環境を区別。最初のBetaの契約を固定 |

M1とM2はM0後に分担できる。M3の型・行設計も並行して調査できるが、runtime対応表との境界を先に合わせる。M4は前段の形が固まってから統合する。

各段の回帰テストはその段で追加する。M5までテストを先送りしない。M0の保存試験は後のDAW契約テストとして残し、捨てる実装を恒久的な土台として扱わない。

### 8.1 レビュー単位

M3のGraph、compile、UIの切替は一体で整合している必要がある。型・固定キー・行操作を準備コミットで検証した後、接続表現の切替を一つのレビュー単位にまとめる。PRを細かくするためだけに、旧index接続の本番互換APIを追加しない。

M2では、製品へ移す保存処理と、API呼び出しの機械的追随を区別する。M4では、新形式を定義する差分、alpha互換コードの削除、fixture更新をコミットで分けられる。生成物や機械的更新の行数を、挙動変更の規模と混同しない。

すべての変更は今回の保存・参照契約に必要な範囲へ限定する。単なる読みやすさ目的の大規模なファイル分割、IR再設計、性能改善は混ぜない。

## 9. 変更ファイルと差分規模の見積もり

### 9.1 見積もりの読み方

現行LOCは空行・コメント・同居テストを含む物理行数である。追加・削除は実装前の予測であり、git diffの実測ではない。リファクタによる移動も両方へ数える。テスト追随は本体と分けた。

調査時点の規模は、engine/srcが64ファイル・26,563行、plugin/srcが14ファイル・6,686行、subhost/srcが8ファイル・3,385行、host-cli/srcが5ファイル・4,919行。全体を書き直す計画ではなく、下表の責務と呼び出しに限定する。

概算の対象は、既存約75〜95ファイル、新規約40〜55ファイル。新規には約30件以上の固定JSONが含まれる。正確なファイル数はテストの配置によって変わる。

表の既存ファイル名は実ファイルへリンクする。「新規候補」は未作成の予定パスであり、構造を成立させるために必要な責務だけを追加する。

### 9.2 engineの保存codec・UUID

| ファイル／現行LOC | 変更内容 | 追加／削除の予測 |
| --- | --- | --- |
| 新規候補：`../../crates/audio-graph-engine/src/persistence.rs`、`../../crates/audio-graph-engine/src/nodes/persistence.rs` | NodeTypeId/NodeData、保存エラー、隣接移行の共通実行、28種類の静的dispatch。Plugin完全payloadは除く | +320〜540 / −0 |
| [nodes/mod.rs][enodes] 932、[lib.rs][elib] 59、[Cargo.toml][ecargo] 21 | UUID/codec境界の接続、NodeKindの直接serdeを文書経路から外す、uuid直接依存 | +35〜75 / −35〜65 |
| 29種類を実装する27ファイル、計4,899行 | 固定UUID、通常28種類の版とcodec、初版payloadの厳格化。下表に全件記載 | +495〜865 / −68〜175 |
| [beats.rs][ebeats] 72、[ratio.rs][eratio] 54、[tremolo.rs][etremolo] 191、[ir/op.rs][eop] 369、[ir/audio_op.rs][eaop] 322、[port.rs][eport] 104 | ネストした保存型・enumの綴りを固定し、未知項目を拒否 | +45〜95 / −8〜25 |
| [unknown.rs][eunknown] 61、[graph.rs][egraph] 1,019、[compile/mod.rs][ecompile] 792 | Unknownへ落として部分実行する保存経路、旧Graph serdeや特例を整理 | +0〜20 / −110〜155 |
| **codec本体小計** | PortKey・行モデル・製品Documentを除く | **約+900〜1,600 / −220〜420** |

Graph/compileのUnknown分岐削除はcodec側だけへ計上し、端点切替側では二重に数えない。

新規2ファイルはそれぞれ共通処理とノード別振り分けを担当する。保存コードが少量なら分割を形式的に増やす必要はない。旧Wire型は、将来その版からの変換が実際に必要になったノードへ追加する。

27ファイルの内訳：

| ファイル／現行LOC | 種類 | 今回の主な変更 |
| --- | --- | --- |
| [constant.rs][econstant] 51 | Constant | UUID、valueの厳格codec、固定出力キー |
| [slot.rs][eslot] 55 | SlotIn | UUID、slotの保存規約、固定出力キー |
| [lfo.rs][elfo] 125 | Lfo | UUID、Rate/Waveform/Beatsの初版契約、固定出力キー |
| [note_follow.rs][efollow] 89 | NoteFollow | UUID、Followの保存名、固定入出力 |
| [envelope.rs][eenvelope] 140 | EnvelopeFollower | detect/attack/releaseの明示保存、固定入出力 |
| [math.rs][emath] 89 | Math | op/bの初版契約、固定入力と出力 |
| [range_map.rs][erange] 90 | RangeMap | 境界値とclampの厳格化、固定ポート |
| [switch.rs][eswitch] 323 | Switch | alpha用SwitchWire削除、Caseレコード、安定キー |
| [audio_io.rs][eio] 140 | AudioIn / AudioOut | 2種類を別UUIDで登録、bus/channelsの契約、固定キー |
| [note_in.rs][enotein] 32 | NoteIn | UUID＋厳格な空payload、固定出力 |
| [plugin.rs][eplugin] 688 | Plugin | UUID、ports境界、行ID、instanceをcompile環境から解決。完全codecは製品側 |
| [delay.rs][edelay] 253 | DelayWrite / DelayRead | 別UUID、line/PortType/timeの契約、固定キー |
| [mix.rs][emix] 266 | Mix | dBを初版契約に固定、MixRow、対ポート削除 |
| [gate.rs][egate] 199 | Gate | fade明示保存、serde補完と作成値の分離、固定ポート |
| [audio_math.rs][eaudiomath] 146 | AudioMath | channels/opの明示保存、固定ポート |
| [note_gate.rs][enotegate] 91 | NoteGate | threshold/invert、固定ポート |
| [key_switch.rs][ekeyswitch] 283 | KeySwitch | KeyRow、キー番号と出力IDの分離 |
| [key_split.rs][ekeysplit] 296 | KeySplit | 帯域ID、統合規則、先頭帯域の昇格 |
| [key_param.rs][ekeyparam] 321 | KeyParam | ValueRow、値入力キー、固定2出力 |
| [note_mute.rs][enotemute] 104 | NoteMute | keysのcodec、固定ポート |
| [note_filter.rs][efilter] 234 | NoteFilter | mode/配列の契約、空配列の意味維持、固定ポート |
| [note_merge.rs][emerge] 84 | NoteMerge | inputs数を行列へ、RowIdと追加削除 |
| [note_delay.rs][enotedelay] 259 | MidiDelay | seconds/beats/syncのcodec、固定ポート |
| [midi_tremolo.rs][emiditrem] 81 | MidiTremolo | keysの明示階層、固定ポート。RowIdは追加しない |
| [audio_tremolo.rs][eaudiotrem] 220 | AudioTremolo | keys/channels/fadeの明示階層、固定ポート |
| [param_to_cc.rs][eparamcc] 103 | ParamToCc | channel/cc、固定ポート |
| [cc_in.rs][eccin] 137 | CcIn | Noneの意味、initialの明示保存、固定ポート |

この表のポート・行変更分は次節の予測へ計上している。codec小計には含めていない。

### 9.3 安定した端点・コンパイル・UI

| ファイル／現行LOC | 変更内容 | 本体の追加／削除予測 |
| --- | --- | --- |
| [port.rs][eport] 104 | PortKey、RowIdと採番、Port.key | +90〜150 / −15〜30 |
| [graph.rs][egraph] 1,019 | stable Link、行削除と接続削除の一体化、保存リンクをpruneしない。pending番号補正を廃止 | +160〜280 / −260〜380 |
| [lib.rs][elib] 59、[nodes/mod.rs][enodes] 932、[widgets.rs][ewidgets] 638 | keyed操作、NodeUi/NodeActionとローカルcontrolの境界 | +70〜130 / −60〜110 |
| 固定22種類・20ファイル、計2,638行 | 固定キーの追加。compile hook本体は原則維持 | +90〜160 / −50〜100 |
| 動的7種類・7ファイル、計2,261行 | 行レコード、採番・追加削除・controls・compileの追随 | +380〜650 / −220〜390 |
| [compile/mod.rs][ecompile] 792、[cx.rs][ecx] 1,125、[audio.rs][ecaudio] 1,564、[notes.rs][ecnotes] 620、[stages.rs][estages] 284、新規候補 `../../crates/audio-graph-engine/src/compile/resolve.rs` | ResolvedGraph、stable→local解決、NodeId→runtime番号。各passの計算方式は維持 | +350〜580 / −100〜190 |
| [ir/mod.rs][eir] 589 | output_registers等の公開メタデータをstable keyへ戻す | +15〜35 / −10〜25 |
| [graph_ui.rs][pgraphui] 1,753、[sockets.rs][psockets] 148 | drag/接続/描画位置/egui ID/live表示をkeyで対応付ける | +180〜320 / −170〜280 |
| [shared.rs][pshared] 1,413、[view.rs][pview] 90の接続部分 | compile環境、ports再発見、live-map接続。文書所有変更は次節 | +50〜100 / −35〜70 |
| [host-cli/main.rs][cli-main] 3,807のGraph構築部分 | keyed接続、行構造、compile環境への追随 | +90〜180 / −70〜150 |
| **端点・compile・UI本体小計** | UUID・codec・文書所有を除く | **約+1,500〜2,600 / −1,000〜1,700** |

graph_uiでは、現在の出力用ID `128 + i as u8` を廃止し、文書epoch・NodeId・方向・PortKeyをegui IDへ使う。古い行のdragやlive値が、同じ表示位置へ来た別行に移らないことを検証する。

### 9.4 製品文書・子stateの所有と保存

| ファイル／現行LOC | 変更内容 | 本体の追加／削除予測 |
| --- | --- | --- |
| [state.rs][pstate] 269（本番165） | alpha単一子項目と外置き表を整理。製品保存Binding、文書型、codecへの接続 | +120〜200 / −130〜165 |
| 新規候補 `../../crates/audio-graph-plugin/src/document.rs` | Editable/Retained、正本、編集操作、snapshot反映条件 | +220〜360 / −0 |
| 新規候補 `../../crates/audio-graph-plugin/src/children.rs` | NodeId↔runtime、ロード・復元・再試行、capture結果 | +180〜300 / −0 |
| [shared.rs][pshared] 1,413（本番1,200） | Patch統合、保存・復元の調停、同時lock取得の整理 | +180〜300 / −220〜340 |
| [plugin.rs][pplugin] 1,136（本番905） | restoreの順序、alpha拒否、新文書適用、開発用override | +35〜70 / −45〜75 |
| [params.rs][pparams] 107 | incomingと保存cacheの区別、owner限定capture、非再入gate | +70〜130 / −10〜25 |
| [view.rs][pview] 90 | 保存名・未解決BindingをDocumentから、native metadataをSubHostから取得 | +35〜70 / −30〜55 |
| [editor.rs][peditor] 931 | Retained表示、通常編集と実行設定の変更をgateする | +15〜35 / −10〜25 |
| [tick.rs][ptick] 291 | capture再試行と保存失敗通知。毎tick全chunk取得にはしない | +10〜25 / −0〜5 |
| [subhost/host.rs][shost] 1,994（本番1,245） | saved表と一括save/load/retryを製品へ移す。単一子の取得・適用API | +60〜110 / −160〜240 |
| [subhost/state.rs][sstate] 178（本番135） | 製品保存型・Base64処理を製品側へ。不要ならファイル削除 | +0 / −135 |
| [subhost/slots.rs][sslots] 349（本番219） | 保存metadataとruntime解決表を分離。未解決の正本は製品へ | +30〜60 / −80〜130 |
| [plugin/lib.rs][plib] 234、[subhost/lib.rs][slib] 83 | 新しい責務に合わせexport整理。DAWクラスIDは変更しない | +6〜18 / −10〜20 |
| [host-cli/main.rs][cli-main]の子state/Binding呼出 | SubHost API変更への機械的追随 | +20〜45 / −20〜45 |
| **所有・保存経路の本体小計** | engine codec・ports処理を除く | **約+1,000〜1,750 / −850〜1,300** |
| 新規候補 `../../crates/audio-graph-plugin/src/state/plugin_data.rs`、文書reader/migrationの不足分 | PluginDataV1、文書版dispatch、重複キー・入力版検証。上のstate.rs接続作業との重複を除いた予備枠 | **約+200〜400 / −0〜60** |

二つのstate関連欄は、初期の型と接続だけで厳格readerやPlugin payload全体まで書き切れると過小評価しないため、別枠にした。実装時に同じファイルへまとめても、責務と見積もり範囲は変わらない。

`Shared.generation` はUI更新用途のまま残す。保存のepoch/revision、runtime InstanceIdのgenerationとは区別する。`host_context.rs` / `touched.rs` は、外部イベントのruntime番号を製品NodeIdへ戻す既存境界の確認対象であり、実際に変更が必要なら上記予備枠内で記録する。

### 9.4a CLIの直接JSON生成も切り替える

host-cli/main.rsにはGraphのJSON化と代入、sub_plugins代入、旧kind literalがある。PortKeyとSubHost APIへの追随だけでは新形式に対応できないため、M4に保存データ生成の切替を含める。

新規候補 `../../crates/host-cli/src/patch_state.rs` へ生成処理を集約する。通常28ノードのNodeDataはengine codecを利用し、文書共通部・端点・PluginData・nice-plugの外側包みは、初回Betaの契約を独立に生成して実wrapperへ渡す。GUI込みの製品crateをリンクしたり、この開発用consumerのためだけに新クレートを分割したりしない。

文書版とPlugin版の定数が製品側にも存在することは、外部consumerを模した検証として意図的に残す。新しい内部structのSerialize結果へ無条件に追随せず、初回Beta形式を生成し続け、最新版wrapperで受理できることを試す。製品APIと同じ関数を呼ぶだけでは、この契約の検証にはならない。

この集約とliteral置換は上のAPI追随とは別に、本体+100〜180 / −100〜200行、実wrapperへのロード確認はテスト+80〜160行を見込む。

### 9.5 台帳、CI、DAW契約、版更新

| ファイル | 変更内容 |
| --- | --- |
| 新規 `../../compatibility/node-type-ids.csv` | 初回29種類のregister。約30行から開始 |
| [xtask/src/main.rs][xtask] 282 | bundle以外のcommand分岐を追加。台帳検査では不要なbundle metadata取得をしない |
| 新規候補 `../../xtask/src/node_ids.rs` | CSV文法・event列・baseとのbyte prefix比較 |
| [xtask/Cargo.toml][xtaskcargo] 10 | UUID検証等に必要な最小依存。engineをリンクするためだけの依存は加えない |
| [.github/workflows/ci.yml][ci] 152 | base SHA取得、台帳・固定fixtureの比較を追加。登録とcodecの整合は既存workspace testで実行 |
| [Cargo.toml][cargo] 46 / [Cargo.lock][lock] 2,966 | uuid直接依存の統一、最終段で製品版を0.2.0系列へ更新 |
| [plugin/testsの新規契約テスト][p-tests-dir] | コンパイル済みregistryと台帳、実exportのclass/parameter/busを確認 |
| 新規 `../../compatibility/fixtures/` | node版別payload、文書版別の完全state、DAW manifest |
| [README][readme]、[roadmap][roadmap]、[architecture][architecture]、関連crate README | Betaの保証起点、alpha読込、保持状態、保存とruntimeの境界、上限を記載 |

台帳・fixture比較のtool/CI本体は追加400〜750行、削除20〜50行を見込む。単にCSVを一つ追加する差分とは区別する。

保存例はbaseから履歴をたどれる全リリースタグを比較対象とする。M5で用意した例はリリースタグに含まれるまで調整できる。タグに含まれた入力ファイルは変更・削除せず、新しいパスへ追加する。内部IRのgolden dumpは保存契約ではないため、このディレクトリへ移さない。

release workflowは既存のmain所属・成功CI・版一致のgateを利用する。新しいCI検査がrelease対象commitの成功判定に含まれることを確認する。release.yml自体の変更は、検査の接続上必要な場合に限る。

外側クラスID、slot_1〜slot_32と数値ID、値域、bus、wrapper-stateキーは、変更対象ではなく固定対象である。manifestは計算式をテスト側へ写しただけにせず、ビルドしたCLAP/VST3から実際に列挙する。OS固有のUUID byte表現等は、同じ論理IDへ正規化して比較する。

### 9.6 テストと固定データの差分

| 範囲 | 主なファイル | 内容・予測 |
| --- | --- | --- |
| engine codec | 新規 `../../crates/audio-graph-engine/tests/node_persistence.rs`、[golden.rs][e-test-golden]、graph/nodesの同居テスト | +320〜580 / −120〜210。各UUIDの具体型、strict reader、隣接・全連鎖移行 |
| 端点・UI・compile追随 | [engine/tests.rs][e-runtime-tests] 6,443、[custom_tests.rs][e-custom-tests] 832、[port_refresh][e-test-ports] 197、[publishing][e-test-publishing] 316、examples2件、pluginのGraph構築テスト | +900〜1,700 / −400〜800。機械的追随とkey固有の回帰試験 |
| 製品文書の所有 | [state_reload][p-test-state] 426、[graph_lifecycle][p-test-graph] 224、[editor_actions][p-test-editor] 499、[audio_path][p-test-audio] 427、[subhost/contracts][s-test-contracts] 597、harness | +650〜1,100 / −260〜450。保存保全のassertを製品層へ移す |
| M0の保存callback | 新規 `../../crates/audio-graph-plugin/tests/daw_state_contract.rs` 候補 | +150〜300。CLAP/VST3の実save、再入・未適用blob・最新chunk |
| 台帳checker | xtaskの同居または統合テスト | +180〜320。既存行改変、削除、再register、二重retire、base不明等 |
| DAW manifest | 新規 `../../crates/audio-graph-plugin/tests/exported_contract.rs` 候補 | +120〜240。実exportの識別子・parameter・bus |
| 文書reader予備 | stateの単体・統合テスト | +100〜200。重複キー、階層ごとの未知項目、誤った参照 |
| **テスト小計** | 既存ファイル内のテストも含む | **約+2,400〜4,500 / −800〜1,500** |
| 固定JSON・台帳・manifest | 新規fixtures群 | **約+800〜1,600**。codec用約28件＋Plugin＋完全文書・manifest等 |
| 製品・開発文書 | README等 | **約+300〜600 / −40〜120**。この計画書の行数は実装見積もりに含めない |

fixtureのNode UUIDはM1で発行した実値を使う。正常ケースとRetainedになるケースを分け、未知ノードを往復できることを正常復元の成功条件にしない。

本体・テスト・固定データ・文書を合計すると、**追加約7,500〜14,500行、削除約3,000〜5,500行**が全体の見積もりとなる。変更の内訳は重複しない作業責務で分けたが、同じファイルを複数段階で編集するため、コミットごとの追加・削除を単純合算した値とは一致しない。

### 9.7 見積もりから分ける追加案

| 条件付き作業 | 追加／削除の目安 | 今回の扱い |
| --- | --- | --- |
| CLAP native audio port IDを共通BusInfoへ渡す | 本体+100〜180 / −25〜60、テスト+80〜160 / −20〜50 | Graphの安定キーとは独立。別レビュー単位 |
| nice-plugにsave hookを追加 | 未見積もり | M0不成立時に仕様・保守方法を決めて再見積もり。現計画の前提にしない |
| alphaの作品移行 | 未見積もり | 要件外 |
| instance上限撤廃・第三者ノード・新DSP | 未見積もり | 要件外 |

CLAP IDを追加する案は、[plugin-host-api/params.rs][hparams]、[clap-host/plugin.rs][clapplugin]、[vst3-host/plugin.rs][vstplugin]とfixtureのBusInfo生成へ影響する。VST3へ架空の恒久IDを作らない。

見積もりが最も変わり得るのは、M0の保存接続と、Graph UIの行構造変更である。M0完了時とM3の代表ノード実装時に、残りの行数を再見積もりする。

## 10. 検証計画とリリースの完了条件

### 10.1 各段の検査

- 各ノードのUUID・data_version・payloadを固定し、期待する具体型と値へ復元する。
- 入力版に対するstrict reader、未来版、未知UUID、版欠落、0、型不一致、重複キーを検査する。
- 各隣接移行を試験し、各公開版のfixtureを現在版まで連鎖させる。
- ノード入力版の検証を先に必要とする横断移行を、テスト専用fixtureで確認する。
- 移行が途中で失敗しても原文が変わらず、nativeロードへ進まないことを確認する。
- 動的7種類で途中削除・追加・順序変更・保存再読込を確認する。末尾削除→保存再読込→追加でもIDを再利用しないことを含める。KeySplit先頭、Mixの対ポート、Pluginの対象切替を独立したケースにする。
- 子欠落・load失敗・chunk適用失敗・capture失敗・再試行・明示削除で、正本の保持と削除を区別する。
- 文書epoch/revisionとruntime世代が違うsnapshotを拒否する。新blob受領からactivateまでのsave、capture途中の新blob受領、子2個のchunkの一括更新を含める。
- 同じNodeId・RowId・register配置の別文書へ切り替えたときに、旧live値とUI操作を破棄する。欠落したalways_onの子と正常経路が共存する場合も確認する。
- 新文書のcompile失敗時に旧文書の音を再生せず、同一文書の編集中エラーでは現行の安全なpublication規則を維持する。
- 音声スレッドの割り当て禁止、processor寿命、ノート回収、latency、publicationの既存検査を維持する。

### 10.2 必要な実行

実装後に、変更したcrateの対象テストを先に実行し、節目で次の既存CI相当を通す。

```text
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --locked
cargo test --workspace
cargo test -p audio-graph-engine
cargo xtask check-node-ids --base <baseline-commit>
cargo build --workspace --release
cargo xtask bundle audio-graph-plugin --release --locked
```

Linuxのwindow試験は現行CIと同様にXvfbを使う。fixture cdylibが必要な試験の前にbuildを行う。新規contract試験の名前は、実装時のファイル名へ合わせる。

音の基準は、依存する第三者プラグインを使わないengineの確定的ケースと、リポジトリのnative fixtureを使う経路を中心にする。丸め誤差の許容値は、各ケースの計算と既存assertに根拠を置く。MIDIは値・順序・sample時刻を確認する。

### 10.3 Beta公開前の受入

1. 全29種類の初版データ、DAW公開ID、保存・復元の主要失敗系に基準がある。
2. 正常保存→復元→再保存→再起動を、対応対象のDAWで確認した記録がある。
3. 子GUIの変更直後の保存が、実際のDAW保存callbackを経由して確認されている。
4. 未対応文書の保持は内側wrapper-stateの保証と明記され、外側のautomation実値やDAWファイル全体の不変を過大に約束していない。
5. 保存に影響する全変更で、文書版・ノード版・公開IDのどこを変えたかをレビューできる。
6. 新形式の保存直後に旧alphaへ戻す互換性は保証しないことを説明している。
7. 対応するOS・CPU・DAWと、ビルドだけ確認した環境を区別している。

## 11. 設計上の判断と未解決事項

### 11.1 この計画で選ぶ案

| 判断 | 採る案 | 他案を採らない理由 |
| --- | --- | --- |
| ノード識別 | 固定UUID＋追記専用event CSV | 名前に意味と互換性を重ねず、廃止記録を残す |
| 版の粒度 | 文書版と型ごとのnode版 | ノード固有の変更を文書全体へ波及させない |
| 変換経路 | 隣接変換の連鎖 | 全版ペアの直接変換を管理しない |
| runtimeへの移行 | compile呼び出しの冒頭のResolvedGraph | 保存・UIのstable keyを、既存の実行番号へ集中的に変換できる |
| 保存所有 | 製品Document | ロード済みの子の集合を保存データの正本にしない |
| Unknown | 文書全体Retained | 解釈できない参照関係を部分編集で壊さない |
| 台帳の実装 | 2列CSV＋小さなchecker | 汎用DB・動的registry・コード生成は不要 |
| native bus ID | 現行能力で本体を成立させ、拡張は別枠 | 外部プラグイン形式の追加対応をGraph移行へ混ぜない |

「このままindexを保存して押し通す」案は、初回差分を小さくできる。ただし、動的行とnative portsのたびに番号補正が必要な現状を残す。今回はBeta前に境界を変えられるため、stable keyへの切替を推奨する。

### 11.2 先に検証するものと、後付けできるもの

最初のBetaで固定するのは、UUID、NodeRecord、PortKeyの保存表現、版の責務、初版payload、DAW公開IDである。公開前には調整可能だが、公開後に意味を変える場合は移行が必要になる。

具体的なUUIDの値、内部ファイルの分割、ResolvedGraphの内部データ構造は実装時に決められる。UUID値は一度台帳へ登録したら使い回さない。内部データ構造は保存契約から独立して変更できる。

未解決の主要事項はM0の保存直前capture方式である。既定案と次善案、その保証差は第7節に示した。計画を先へ進める条件を置き、未確認のまま「最新stateを保存できる」として実装を完了扱いにしない。

### 11.3 調査・見積もりの限界

この計画は現行ソースの読み取り、呼び出し検索、物理行数の集計、担当範囲を分けた設計レビューに基づく。今回は実装を作っていないため、差分量・性能・実装時間は未実測である。

保存互換性の調査で確認した再現結果は[詳細調査][audit]に記録している。今回新しく指摘したsave callback方式は、依存コードと規格を確認した段階であり、M0の実証はまだ行っていない。

## 改訂履歴

| 日付 | 内容 |
| --- | --- |
| 2026-10-31 | 文書版とnode版の分離、隣接移行、固定UUID、register/retireの追記専用CSVを前提に、ファイル別作業・M0〜M6・差分予測を作成 |

[enodes]: ../../crates/audio-graph-engine/src/nodes/mod.rs
[elib]: ../../crates/audio-graph-engine/src/lib.rs
[ecargo]: ../../crates/audio-graph-engine/Cargo.toml
[ebeats]: ../../crates/audio-graph-engine/src/nodes/beats.rs
[eratio]: ../../crates/audio-graph-engine/src/nodes/ratio.rs
[etremolo]: ../../crates/audio-graph-engine/src/nodes/tremolo.rs
[eop]: ../../crates/audio-graph-engine/src/ir/op.rs
[eaop]: ../../crates/audio-graph-engine/src/ir/audio_op.rs
[eport]: ../../crates/audio-graph-engine/src/port.rs
[eunknown]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/unknown.rs
[egraph]: ../../crates/audio-graph-engine/src/graph.rs
[ecompile]: ../../crates/audio-graph-engine/src/compile/mod.rs
[ecx]: ../../crates/audio-graph-engine/src/compile/cx.rs
[ecaudio]: ../../crates/audio-graph-engine/src/compile/audio.rs
[ecnotes]: ../../crates/audio-graph-engine/src/compile/notes.rs
[estages]: ../../crates/audio-graph-engine/src/compile/stages.rs
[ewidgets]: ../../crates/audio-graph-engine/src/nodes/widgets.rs
[eir]: ../../crates/audio-graph-engine/src/ir/mod.rs
[pgraphui]: ../../crates/audio-graph-plugin/src/graph_ui.rs
[psockets]: ../../crates/audio-graph-plugin/src/sockets.rs
[pshared]: ../../crates/audio-graph-plugin/src/shared.rs
[pview]: ../../crates/audio-graph-plugin/src/view.rs
[cli-main]: ../../crates/host-cli/src/main.rs
[pstate]: ../../crates/audio-graph-plugin/src/state.rs
[pplugin]: ../../crates/audio-graph-plugin/src/plugin.rs
[pparams]: ../../crates/audio-graph-plugin/src/params.rs
[peditor]: ../../crates/audio-graph-plugin/src/editor.rs
[ptick]: ../../crates/audio-graph-plugin/src/tick.rs
[plib]: ../../crates/audio-graph-plugin/src/lib.rs
[shost]: ../../crates/subhost-adapter/src/host.rs
[sstate]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/subhost-adapter/src/state.rs
[sslots]: ../../crates/subhost-adapter/src/slots.rs
[slib]: ../../crates/subhost-adapter/src/lib.rs
[xtask]: ../../xtask/src/main.rs
[xtaskcargo]: ../../xtask/Cargo.toml
[ci]: ../../.github/workflows/ci.yml
[cargo]: ../../Cargo.toml
[lock]: ../../Cargo.lock
[p-tests-dir]: ../../crates/audio-graph-plugin/tests
[readme]: ../../README.md
[roadmap]: ../../docs/roadmap.md
[architecture]: ../../docs/architecture.md
[e-test-golden]: ../../crates/audio-graph-engine/tests/golden.rs
[e-runtime-tests]: ../../crates/audio-graph-engine/src/engine/tests.rs
[e-custom-tests]: ../../crates/audio-graph-engine/src/engine/custom_tests.rs
[e-test-ports]: ../../crates/audio-graph-engine/tests/port_refresh.rs
[e-test-publishing]: ../../crates/audio-graph-engine/tests/publishing.rs
[p-test-state]: ../../crates/audio-graph-plugin/tests/state_reload.rs
[p-test-graph]: ../../crates/audio-graph-plugin/tests/graph_lifecycle.rs
[p-test-editor]: ../../crates/audio-graph-plugin/tests/editor_actions.rs
[p-test-audio]: ../../crates/audio-graph-plugin/tests/audio_path.rs
[s-test-contracts]: ../../crates/subhost-adapter/tests/contracts.rs
[hparams]: ../../crates/plugin-host-api/src/params.rs
[clapplugin]: ../../crates/clap-host/src/plugin.rs
[vstplugin]: ../../crates/vst3-host/src/plugin.rs
[audit]: compatibility-audit.md
[econstant]: ../../crates/audio-graph-engine/src/nodes/constant.rs
[eslot]: ../../crates/audio-graph-engine/src/nodes/slot.rs
[elfo]: ../../crates/audio-graph-engine/src/nodes/lfo.rs
[efollow]: ../../crates/audio-graph-engine/src/nodes/note_follow.rs
[eenvelope]: ../../crates/audio-graph-engine/src/nodes/envelope.rs
[emath]: ../../crates/audio-graph-engine/src/nodes/math.rs
[erange]: ../../crates/audio-graph-engine/src/nodes/range_map.rs
[eswitch]: ../../crates/audio-graph-engine/src/nodes/switch.rs
[eio]: ../../crates/audio-graph-engine/src/nodes/audio_io.rs
[enotein]: ../../crates/audio-graph-engine/src/nodes/note_in.rs
[eplugin]: ../../crates/audio-graph-engine/src/nodes/plugin.rs
[edelay]: ../../crates/audio-graph-engine/src/nodes/delay.rs
[emix]: ../../crates/audio-graph-engine/src/nodes/mix.rs
[egate]: ../../crates/audio-graph-engine/src/nodes/gate.rs
[eaudiomath]: ../../crates/audio-graph-engine/src/nodes/audio_math.rs
[enotegate]: ../../crates/audio-graph-engine/src/nodes/note_gate.rs
[ekeyswitch]: ../../crates/audio-graph-engine/src/nodes/key_switch.rs
[ekeysplit]: ../../crates/audio-graph-engine/src/nodes/key_split.rs
[ekeyparam]: ../../crates/audio-graph-engine/src/nodes/key_param.rs
[enotemute]: ../../crates/audio-graph-engine/src/nodes/note_mute.rs
[efilter]: ../../crates/audio-graph-engine/src/nodes/note_filter.rs
[emerge]: ../../crates/audio-graph-engine/src/nodes/note_merge.rs
[enotedelay]: ../../crates/audio-graph-engine/src/nodes/note_delay.rs
[emiditrem]: ../../crates/audio-graph-engine/src/nodes/midi_tremolo.rs
[eaudiotrem]: ../../crates/audio-graph-engine/src/nodes/audio_tremolo.rs
[eparamcc]: ../../crates/audio-graph-engine/src/nodes/param_to_cc.rs
[eccin]: ../../crates/audio-graph-engine/src/nodes/cc_in.rs
