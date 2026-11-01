# v0.2.0-beta に向けた互換性調査

調査日：2026-10-26。対象：`main` / `v0.1.6-alpha`、コミット `68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c`。

Betaで何を維持すると約束するかを決めるため、現行の保存形式、DAWとの接続、公開Rust API、Git履歴を調べた。**現状にはデータ保全の仕組みがある一方、実行互換や付随stateの保持には不足がある。** 保存契約と内部実装の境界を整えることが、今後の互換性維持に必要である。

方針の更新：この調査後、利用者から「互換性の保証はBeta以降とし、v0.1.*からの破壊的変更は許容する」と指定された。本資料のalpha履歴は今後の設計判断の根拠として残す。alpha用の移行は要件に含めず、現行の設計と作業手順は[v0.2.0 設計・実装計画](plan.md)へまとめた。

1. 保存形式には旧形式の移行と読めないデータの保全がある。ただし、文書の形式番号は現在も `1` であり、過去の変更を十分に識別できない。
2. 公開タグをまたいで、ノードの削除、LFOの保存形の変更、Mixの値の単位変更などが起きている。読めても音が変わる変更もある。
3. 現行の保全処理とテストには限界がある。旧LFOが未知ノードになっても往復テストは成功する。また、読めないPluginノードのJSONが残っても、別に保存した子プラグインの状態が失われるケースを再現した。
4. DAWのクラスIDと32個のスロットIDは固定を意図した設計になっている。一方、Rust APIとCLIは安定性を約束していない。Betaですべてを一度に固定する必要はない。

本文の「現状」はコードで確認した事実、「再現確認」は今回実行した結果である。「提案」は未採用の方針であり、実装を変更したものではない。参照リンクは原則として調査対象コミットに固定している。

保存データの詳細は第2〜5節、DAW・実行環境・Rust APIは第6〜8節、変更履歴は第9節、今後の方針は第10〜11節にある。付録Aには全29ノードの保存フィールドを載せた。

## 1. 何を「互換」と呼ぶかで、守る対象が違う

| 面 | 利用者が期待すること | 現在の契約・構造 |
| --- | --- | --- |
| DAWでの同一性 | 更新後も同じプラグインとしてプロジェクトを開ける | FX/InstrumentそれぞれのVST3 class ID、CLAP ID |
| 保存データの読み込み | 旧作品・プリセットを復元できる | nice-plugの外側stateと、その中のWrapperState、Graph、子state |
| データの保全 | 読めない部分があっても、再保存で元データを失わない | 文書全体の保持、Unknownノード、未解決の子プラグイン。保持範囲に例外あり |
| 配線・制御対象 | 同じ接続が同じ入力・パラメータを指す | ノードID、ポート番号、子instance番号、parameter ID |
| 音・MIDIの動作 | 同じ作品が同じ制御・発音になる | 単位、既定値、正規化曲線、優先順位、評価周期、遅延、Resetなど |
| 外部プラグイン対応 | 同じVST3/CLAPを読み込み、状態を戻せる | backend実装、対応機能、バス制約、第三者プラグイン自身のstate |
| RustソースAPI | 利用側コードが更新後もコンパイル・動作する | 公開型、関数、trait、feature、ツールチェーン |
| 設定・CLI・配布環境 | 設定や自動処理が引き継がれ、同じ環境で使える | config.json、plugins.json、CLI引数、bundle、OS・CPU・GUI要件 |

「新しい版で古いデータを使う」を後方互換、「古い版で新しいデータを扱う」を前方互換として以下で区別する。前方互換には、実行できなくてもデータだけ残すという選択もある。

現行READMEは製品全体をalphaとし、任意のリリースに破壊的変更があり得ると説明している。ホストライブラリのAPIは内部利用が主で不安定、CLIは開発用で安定性の約束なし、と明示されている。[製品の説明][readme]・[CLIの位置づけ][cli]

## 2. DAWの保存データは複数の層に分かれている

保存の中心は、DAWが保持するプラグインstate（復元に使う設定・状態）である。専用拡張子を持つAudioGraphプリセットや、一般利用者向けの独立したJSON import/export機能は、今回確認した現行実装では見つからなかった。コード中の「preset」は主にDAWから渡されるstateを指す。

```text
DAWのプロジェクト／DAWが管理するプリセット
└─ AudioGraphのプラグインstate（nice-plug）
   ├─ version：製品バージョン文字列
   ├─ params：slot_1 ... slot_32 の実値
   └─ fields
      └─ "wrapper-state"：JSON化された永続フィールド
         └─ WrapperStateのJSON文字列
            ├─ version / written_by
            ├─ slots：表示名と子パラメータへの割り当て
            ├─ sub_plugins：子の参照情報とBase64のstate
            ├─ graph：ノード、配線、復帰待ち配線、ID採番値
            └─ sub_block / param_resolution
```

### 2.1 nice-plugが所有する外側の形式

ロックされた依存は `nice-plug 0.4.2` / `nice-plug-core 0.4.2`。外側は次の形を持つ。

- `version: String`：AudioGraphの製品版。
- `params: BTreeMap<String, ParamValue>`：文字列parameter IDから値への表。値は `f32 / i32 / bool / string` のタグ付き表現。
- `fields: BTreeMap<String, String>`：永続フィールド。個々の値もJSON文字列化する。

AudioGraphは `#[persist = "wrapper-state"]` で `RwLock<String>` を永続化する。このため、WrapperStateのJSONは外側から見ると文字列の中に入る。32個のスロットの**実値**は外側の `params`、名前や割り当ては内側の `slots` に分かれている。内側JSONだけを移せばDAW state全体を再現できる、という構造ではない。

現行構成はnice-plugのzstd featureを有効にしておらず、プラグインstateは通常のJSONとして組み立てる。これはDAWプロジェクトファイル全体がJSONだという意味ではない。外側stateの互換性にはnice-plugの変更も関わる。[AudioGraph側の永続化宣言][params]・[依存版][lock]・[確認したnice-plugの型][nice-state]・[エンコード処理][nice-wrapper-state]

### 2.2 WrapperStateの全フィールド

| JSONキー | Rust型 | 意味 | 欠落時・旧形式への対応 |
| --- | --- | --- | --- |
| `version` | `u32` | 文書の形式番号 | 必須。現行は1。`>1`なら復元を止める。0を拒否する検査はない |
| `written_by` | `Option<String>` | 保存した製品版 | 省略可。現在は `0.1.6` |
| `slots` | `Vec<Slot>` | 名前・割り当ての表 | 必須。読み込み後は現在の32枠に合わせる |
| `sub_plugin` | `Option<SubPluginRef>` | 旧単一子プラグイン参照 | 省略可。現行の複数子表が空ならinstance 0として使う |
| `sub_state` | `Option<String>` | 旧単一子のBase64 state | 省略可。上記と組にして移行 |
| `sub_plugins` | `Vec<InstanceState>` | 現行の子インスタンス表 | 欠落は空。非空なら旧単一子の項目より優先 |
| `graph` | `Option<serde_json::Value>` | 保存グラフ | 欠落はグラフ導入前のstateとして扱い、既定の配線を作る |
| `sub_block` | `u32` | audio feedback用quantum、単位はsample | 欠落は32 |
| `param_resolution` | `u32` | parameterの評価間隔、単位はsample | 欠落は32。旧 `sub_block` の値は引き継がない |

現行の `STATE_VERSION` は `1`。コードのdocは破壊的なschema変更で上げるものとしているが、実際の履歴には番号を変えずに保存形や意味を変えた例がある。

`written_by` は読み込み可否を決める番号ではなく、新版で保存された場合の警告用である。比較は `major.minor.patch` の数値だけで、`-alpha`、`-beta.1` などの接尾辞を無視する。欠落・解釈不能な文字列なら新版警告は出ない。同じ `0.2.0` のbeta.1とbeta.2の間に形式差が生じても、今の比較では区別できない。[型・版比較・旧単一子移行][state]

最小の空グラフを含む内側文書は、たとえば次の形になる。通常保存時のスロット表は32枠であり、この例の空表は読み込み時に補われる。

```json
{
  "version": 1,
  "written_by": "0.1.6",
  "slots": [],
  "graph": {
    "nodes": [],
    "links": [],
    "next_id": 0
  },
  "sub_block": 32,
  "param_resolution": 32
}
```

`graph` がないことと、空グラフを明示したことは異なる。前者は旧state用の既定グラフを作る。後者は空の作品として無音になる。旧stateのinstance 0をロードできた場合だけ、その子を含む既定配線を作る。ロードできない場合のデータ保全には、第5節に記す例外がある。[復元処理][restore]・[既定配線の採用][default-patch]

## 3. グラフでは型名・フィールド名・ポート順序も保存契約になる

### 3.1 Graph、Node、Link

| 構造 | 保存するもの | 規約 |
| --- | --- | --- |
| `Graph` | `nodes`、`links`、`pending_links`、`next_id` | pending_linksは欠落時空、空なら省略。他の3項目は必須 |
| `Node` | `id: u32`、`pos: [f32;2]`、`always_on: bool`、`kind` | pos欠落は[0,0]、always_on欠落はfalse |
| `Link` | `from: u32`、`from_port: u8`、`to: u32`、`to_port: u8` | from_port欠落は0。旧名 `input` をto_portの別名として読む |
| `PendingLink` | 元のLink、`output: Option<u16>`、`input: Option<PluginInput>` | 一時的に消えた子プラグインの接続先を記録 |
| `PluginInput` | `Audio(u8)`、`Notes`、`Parameter(u8)` | audioはバス番号、parameterはユーザーが選んだ行番号 |

ノードIDはグラフ内の同一性を表す。読み込み時の `prune()` では、採番値が既存の最大ID以下なら、最大IDの次へ補正する。配線端点は文字列のポートIDではなく番号なので、ノードの入力・出力順序を変えると保存済みの配線の意味が変わる。

Graphには編集対象だけを保存する。コンパイル結果のProgram、メモリアドレス、オーディオバッファ、演奏中のDSP状態は保存しない。たとえばKeyParamの演奏中の選択状態をプリセットへ持ち越す設計ではない。保存を戻す操作と、演奏中の再コンパイルで実行状態を保つ処理は別である。[Graphの定義][graph]・[KeyParamの復元テスト][keyparam-test]

### 3.2 NodeKindのJSON表現

普通のノードは `{"Constant":{"value":0.5}}` のように、enum variant名をキー、その中を設定値として保存する。`NoteIn` はデータを持たず、文字列 `"NoteIn"` になる。UI表示名はこの保存名とは別に変更できる。

現行は29種類の既知ノードと `Unknown` を持つ。現在の保存名は付録Aに列挙した。`Constant` や `Lfo` の綴り、mode enumの綴り、フィールドの型・単位・既定値、配列の順序が互換性に関わる。たとえば次は現在の契約である。

| 対象 | 現在の保存上の意味 |
| --- | --- |
| `Mix.gains` | 各入力のdB値。省略・不足要素は0dB。gain入力ソケットもdB |
| `Lfo.rate` | `{"Hz":数値}` または `{"Beats":{"num":整数,"den":整数,"triplet":真偽値}}` |
| `Beats` | 拍の分数。triplet欠落はfalse。分母0は計算時1として扱う |
| `Switch` | `values` と `thresholds`。旧off/on/thresholdを読む専用変換がある |
| `DelayRead/DelayWrite` | line番号とPortTypeで同じdelay lineを参照。audioとparameterを区別 |
| `Plugin` | 子instance番号と発見済みports。子のファイルやstateはGraphの外 |

`Unknown` はenumの最後のuntagged variantで、既知の形式として読めなかったJSON値を保持する。未知の名前だけでなく、`Lfo` など既知の名前でも中身の型が変わっていればUnknownになる。これにより文書全体を開ける一方、そのノードは実行されない。[NodeKind][node-kind]・[Mix][mix]・[LFO][lfo]・[Beats][beats]・[Switchの移行][switch]

### 3.3 子プラグインのportsを保存する理由

`PluginPorts` は次を保存する。各フィールドは欠落時に空・false・0へ補われる。

- `audio_in: Vec<u16>`、`audio_out: Vec<u16>`：各バスのチャンネル数。
- `audio_out_shown: Vec<u16>`：表示する出力バスの番号。配列の順がソケット順。
- `accepts_notes: bool`：note入力の有無。
- `params: Vec<ParamPort>`：選択したparameterの `id: u32` と `name: String`。
- `latency: u32`：発見時の遅延sample数。

子が未インストールでもノード形状と配線を表示するため、発見結果をGraphにも保存する。通常の入力順序はaudio buses、note入力、選択parameter列である。

旧データで `audio_out_shown` が空なら「全バス表示」という意味を持つ。現行の移行処理は主出力と配線済みの出力だけを選び、Linkのポート番号も付け替える。出力バスのある新規ノードは、主出力だけの `[0]` を使う。

メタデータ再取得時の `update_plugin_ports()` は、入力の役割と出力バス番号で配線を移す。消えた端点はpending_linksへ保留し、戻れば復元する。ユーザーが明示的に削除した接続は復元対象から外す。

この保護が識別するのはバス番号やparameter行である。第三者プラグインが「同じ番号のバスを別の用途へ変える」場合、バスの意味まで照合する保存IDはない。また通常の `prune()` は存在しない端点や型不一致のリンクを削除する。すべての不正接続をpendingに残すわけではない。[portsの定義][plugin-node]・[更新と移行][graph-refresh]・[検証][ports-test]

## 4. 子プラグインの状態は不透明なバイト列として預かる

### 4.1 同じ子を見つけるための情報

`InstanceState` は `instance: usize`、`reference: SubPluginRef`、省略可能な `state: String` を保存する。state文字列はBase64であり、instanceは疎な番号である。子を削除しても後続の子の番号を振り直さない。

`SubPluginRef` の4項目はすべて必須である。

| 項目 | 役割 |
| --- | --- |
| `format` | 現行の識別タグは `"vst3"` / `"clap"`。未知文字列も保存自体は可能 |
| `plugin_id` | 本来の同一性。VST3はOS非依存のclass IDのhex、CLAPはplugin ID |
| `path_hint` | 最後に見つけた場所。ファイルの同一性を決めるものではない |
| `display_name` | 見つからない子を表示するための名前 |

復元は既存path_hintを優先し、その後、保存済みcatalogueにある同じformat/idの候補を試す。pathが存在しても別のIDしか公開していなければ不採用になる。復元中に全ディスクを走査する処理はなく、catalogueにない移設先は再スキャンで発見する。[子stateの型][child-state]・[候補検索][candidates]

同じIDの複数バージョンがインストールされていても、保存参照に「必要な子の製品版」やバイナリhashはない。どのファイルをロードできたかと、それが旧stateを同じ意味で扱うかは別の問題になる。

### 4.2 子stateの中にもAudioGraph側が決めた形式がある

CLAPではstate extensionが返すバイト列をそのまま保存する。VST3ではcomponentとcontrollerを別々に取得し、次の独自包み形式へまとめる。

```text
u32 little-endian : componentのbyte長
u32 little-endian : controllerのbyte長
componentのbytes
controllerのbytes
```

この包み形式にはmagicや独立したversionがない。内側のcomponent/controllerの意味は第三者プラグインに任せるが、長さと並びはAudioGraphの保存契約である。現行のVST3復元はcomponentのsetState結果を検査する一方、controllerのsetComponentState/setStateの戻り値は検査していない。したがって、読み込み成功という結果だけからcontrollerまで完全に復元できたとは言えない。[VST3のstate処理][vst-state]・[CLAPのstate処理][clap-state]

保存時には子のtickを実行してからstateを取る。取得に失敗した場合はログを出し、保持済みの以前のchunkを残す。読み込みに失敗した子も参照とchunkを残し、ほかの子の復元を継続する。再スキャン後には再試行できる。[SubHostの保存・復元][host-state]

### 4.3 スロットの割り当ては名前よりIDを優先する

`Slot` は省略可能な `name` と `binding` を持つ。Bindingは次の組である。

```text
instance: u32（欠落時0）
plugin_id: String
param_id: u32
param_name: String
```

割り当ては `(instance, plugin_id, param_id)` で解決する。パラメータの列挙順や表示名が変わっても同じIDを探せる。見つからなければ割り当てを残して未解決にする。反対に、同じIDの意味を子プラグインが変更した場合はAudioGraph側では検出できない。

表の読み込み時は現在の32枠へresizeする。短ければ空Slotを追加し、長ければ末尾を切る。将来の版でスロット数を増やした後、現行へ戻して保存すると、追加分の割り当てを失う可能性がある。[SlotとBinding][slots]

## 5. 読めないデータを残す範囲には、明確な限界がある

### 5.1 復元の順序

現行の `Wrapper::restore_state()` は、次の順に進む。

1. 永続文字列が空なら新規グラフを作る。
2. WrapperStateを読み、versionを確認してGraphを読み込む。
3. 失敗した場合は文字列をそのまま保持し、復元エラーを記録する。
4. 成功した場合は実行設定とGraphを戻し、子プラグインを復元する。
5. グラフ欠落時は旧state用の既定配線を作る。
6. 所有するPluginノードのない子を削除し、portsを再取得してcompile/publishする。
7. 成功経路では、その場で `store_state()` を呼び、永続文字列を作り直す。

Graphを `serde_json::Value` で格納していても、起動時には具体型のGraphへ変換し、再保存する。そのため「graphがValueだから未知の内容をすべて残す」という保証にはならない。[復元処理][restore]・[再保存処理][store]

### 5.2 ケース別の挙動

| 入力・失敗 | 読み込み後の動作 | 再保存時の扱い |
| --- | --- | --- |
| 内側文書が不正JSON、WrapperStateが読めない | 無音、復元エラー、編集を制限 | 元の永続文字列をそのまま保持 |
| `version > 1` | 同上 | 同上 |
| Graph全体の必須構造が読めない | 同上 | 同上 |
| 未知のノード、または既知ノードの構造不一致 | Unknownとして残す。他の読める経路は実行 | kindの元JSONとその配線を保持 |
| 既知型に未知フィールドが追加されている | 読み込みに成功する場合、そのフィールドを無視 | 具体型にないフィールドは失う |
| 子がない、未知format、子state読込失敗 | 子を未ロードとして残す。残りを復元 | 既知Pluginノードが所有する参照・chunk・配線は保持 |
| graph欠落の旧stateでinstance 0を復元できない | その子を含まない既定グラフを作る | 所有ノードなしと判定し、子の参照・chunkを削除する経路がある |
| 既知Pluginの構造が読めずUnknownになる | ノードJSONは残るが、子の所有者として認識しない | 対応する `sub_plugins` のchunkを削除するケースあり |
| 子のバスが一時的に消える | 対応接続をpendingへ | バスの復帰を待てる形で保存 |
| 通常の既知ノード同士の不正リンク | pruneで削除 | 削除後のグラフを保存 |

文書全体の保持は**内側のwrapper-state文字列**についての保証である。DAWファイル全体やnice-plugの外側stateをbyte単位でそのまま残す保証ではない。正常なpresetをロードするか、明示的なClear/Resetで置き換えるまで保持する。[全文書の保持][store]・[復元テスト][reload-tests]

### 5.3 今回再現した保持・復元の制約

**旧LFOはデータを残せるが、LFOとして動かない。** 現在のgolden fixtureには `"rate":{"Beats":2.0}` がある。現行型で読むと、そのLFOはUnknownになる。`unreadable_count()` は1だった。元JSONを戻せるため、往復保存とvariant名のテストは両方成功する。[該当fixtureとテスト][golden]

**未知フィールドは、編集しなくても内部保存表現から消える。** `Constant` に `future_field` を加えると、既知ノードとして読み込まれ、そのフィールドだけが再シリアライズで消えた。WrapperStateへ追加した未知フィールドも、activateに伴う再保存で消えた。元のDAWファイルが確定的に変わるのはDAWが保存したときだが、DAWへ渡す内部文字列はすでに変わっている。

**Unknown化したPluginの付随stateは保持されない。** テスト用CLAP子を1個保存し、Graph内のそのPluginのportsを読めない形へ変更して再ロードした。結果は `Unknown 1個`、元のkind JSONは保持、`sub_plugins 1個 → 0個` だった。所有判定が `NodeKind::Plugin` だけを数え、子をunloadすると保存chunkも消すためである。[所有判定][ownership]・[unload処理][unload]

**graphのない旧stateでも、復元できない子の参照とstateが消える。** `sub_plugin/sub_state`を持つ旧文書で、子のformatを未対応の文字列にしてロードした。instance 0をロードできないためPluginノードを含まない既定グラフができ、保存された子の数は1から0へ減った。旧単一子形式を読む処理は存在するが、子の復元失敗まで含めて保全できているわけではない。[既定配線][default-patch]・[所有判定][ownership]

これらは異なる問題である。旧LFOには旧形からの変換が必要であり、未知フィールドには保存方針、子stateの消失には付随データの所有・保全方針が必要になる。

新版由来の警告も永続的な履歴にはならない。再保存時に `written_by` は現在版へ更新される。今回のprobeでも `999.0.0 → 0.1.6` を確認した。未知フィールドをすでに失ったデータを再度開いても、元が新版由来だったことをこの値からは判断できない。

## 6. DAWに公開する識別子とパラメータ

### 6.1 二つのクラスと固定バス

同じbundleがFXとInstrumentの二つを公開する。以下はソースの宣言値である。

| 項目 | FX | Instrument |
| --- | --- | --- |
| 表示名 | Audio Graph FX | Audio Graph Instrument |
| VST3 class ID | `21f59683-14c0-466e-911b-cc12b7853aaa` | `c6d15c26-fa9c-43b4-bd58-e7f061c7d794` |
| CLAP ID | `io.github.helgev-in-arcana.audio-graph.fx` | `io.github.helgev-in-arcana.audio-graph.instrument` |
| main input | stereo 2ch | なし |
| main output | stereo 2ch | stereo 2ch |
| aux input | Sidechain、stereo 2chを1本 | 同左 |
| aux output | 宣言なし | 宣言なし |
| MIDI input | `MidiConfig::MidiCCs` | 同左 |

コードはVST3 IDを固定すると明記する。IDを変えると、既存作品から見れば別のプラグインになる。外側のバスは固定宣言で、内部にロードする子の可変バスとは別である。[クラス・layout宣言][classes]

製品版の申告は `CARGO_PKG_VERSION`、現在は `0.1.6`。Gitタグの `-alpha` はCargo版には含まれない。release workflowもタグとCargo版の比較では接尾辞を落とす。Betaというタグを付けるだけで、stateの形式番号や警告の判定が変わる処理はない。[workspace版][cargo]・[release workflow][release-ci]

### 6.2 32スロットの契約

| 項目 | 現在値 |
| --- | --- |
| 文字列ID | `slot_1` ～ `slot_32` |
| 表示名 | `Slot 1` ～ `Slot 32` |
| 型 | FloatParam |
| 範囲 | 線形0.0～1.0 |
| 初期値 | 0.0 |
| パラメータgroup | なし |
| 子への割り当て | 内部のBindingで変更 |
| DAWスロットと直接parameter配線の競合 | `PreferDirect`。優先ソース内では最後のlaneが優先 |

子を入れ替えてもDAWのautomation先IDを変えない設計である。スロットを増減・並べ替えする際は、文字列ID、数値ID、順序、state内の配列添字を別々に確認する必要がある。[パラメータ宣言][params]・[製品設定][config]・[優先順位][slots]

nice-plug 0.4.2はVST3/CLAPの両方で文字列IDを数値hashへ変換する。UTF-8の各byteに対し、32bitの `h = h * 31 + byte` を計算し、最後に最上位bitを落とす。計算上、`slot_1 = 1248030256`、`slot_32 = 34232384`。今回はバイナリからの列挙では照合していない。

この算出処理もautomation互換性の一部である。リポジトリ内に32個の数値IDを固定したsnapshotテストは見つからなかった。フレームワーク更新時には、文字列が同じことだけでなく実際に公開されるIDの一致を確認したい。[hash実装][nice-hash]

VST3ではMIDI CC受信用として、nice-plugが `130 × 16 = 2080` 個のhidden/read-onlyパラメータを追加する。「32個」は利用者向けスロット数であり、VST3の列挙総数を意味しない。[MIDI設定と説明][classes]

### 6.3 MIDIとautomationの範囲

NoteOn/Off、per-note expression、CC、pitch bend、channel pressure、program change等を内部イベントへ変換する。外側から受けたイベントのportは0に集約し、pitch bendはnice-plugの0～1から内部の−1～1へ変換する。`SysExMessage = ()` なのでSysExは転送しない。

通常のMIDI出力ポートは宣言していない。内部で終了したvoiceをDAWへ知らせる `VoiceTerminated` の送信はあるが、汎用のMIDI出力機能とは区別する。現行依存のCLAPラッパーはnote input 1本、ID 0で、CLAP/MIDI dialectを公開する。[変換処理][events]・[nice-plug側の宣言][nice-clap]

`SAMPLE_ACCURATE_AUTOMATION` はfalseで、nice-plugによるparameter変更ごとのbuffer分割は無効。AudioGraph側がparameter resolutionとscheduleで処理する。この設定やイベント補間方式も、同じautomationから何が出るかに関わる。

## 7. 設定ファイル、キャッシュ、実行環境

### 7.1 config.jsonは利用者設定、plugins.jsonは再生成可能なキャッシュ

| ファイル | 保存内容 | 形式番号 | 不正な内容を読んだとき |
| --- | --- | --- | --- |
| config.json | `directories: Vec<PathBuf>`、`pinned: Vec<PathBuf>` | なし | 空設定として扱う。次の保存前に元ファイルを退避 |
| plugins.json | `modules`、各moduleのpath/format/stamp/classes/error | なし | 空catalogueとして扱い、再スキャン可能 |

configはstruct全体にserde defaultがある。`extra_directories` を `directories` の旧名として受け入れる。ファイルが存在しない初回だけ標準フォルダを登録し、明示的な空リストは空のままにする。未知フィールドは無視され、正常に読めたファイルの再保存で失われる。

不正configは次回保存前に `.json.unreadable-<Unix秒>` へ退避する。通常保存は `.json.new` にwrite/syncしてからrenameする。プロセス内のcacheとファイルのmtimeで再読み込みを管理する。[設定の定義と保存][settings]

配置は次のとおり。`AUDIO_GRAPH_CONFIG` でconfigファイルの場所を上書きでき、plugins.jsonはその隣に置く。

| OS | configの既定パス |
| --- | --- |
| Windows | `%LOCALAPPDATA%\AudioGraph\config.json` |
| macOS | `$HOME/Library/Application Support/AudioGraph/config.json` |
| Linux | `$XDG_CONFIG_HOME/audio-graph/config.json`、未設定なら `$HOME/.config/audio-graph/config.json` |

directoriesとpinnedはローカルパスを保存する。同じ設定ファイルを別OSへコピーして同じ意味になる契約ではない。子の参照情報にpath以外のIDがあることとは対照的である。

catalogueの概形は次のようになる。

```text
modules[]
  path, format
  stamp { modified: Unix秒, size: byte数 }
  classes[] { id, name, category, is_instrument }
  error?
```

bundle内の最新mtimeと総サイズで再スキャン要否を判定し、子が申告する製品版は使わない。失敗もstampとともに記録する。再生成できるため、将来の形式変更では保存作品と同じ強さの移行を求める必要は薄い。ただしcacheがなければ移設済みの子を復元する候補が減り、再スキャンが必要になる。[catalogue][catalogue]

### 7.2 容量も、読み込める作品の範囲を決める

| 制限・既定 | 現在値 |
| --- | --- |
| 子プラグイン数 / DAWスロット数 | 16 / 32 |
| グラフから直接制御する子parameter lane | 64 |
| audio制御lane | 16 |
| register / LFO状態 | 256 / 64 |
| 単一audio busの最大channel | 2 |
| 内部で扱うaux busの上限 | 3 |
| audio delay line / parameter delay line | 8 / 16 |
| delayの上限 | 10秒 |
| 遅延補償の経路数 / 長さ | 8 / 32768samples未満（最大32767） |
| 同時追跡note | 256 |
| parameter resolution | 1, 4, 16, 32, 64, 128samplesから選択。既定32 |

上限を縮めれば、以前コンパイルできた作品を拒否することがある。上限を広げた版の作品を旧版が開く場合にも同じ問題がある。audio delayの最短長は1quantum、parameter delayは1評価行なので、評価周期の変更は音にも関わる。[製品容量][config]・[engine容量][limits]・[評価周期][schedule]

ロードマップには子の16個制限の撤廃、出力バスを宣言しない子がaudioコンパイル対象から外れる問題などが挙がっている。これらを実装する際も、保存形式と実行可能範囲を一緒に確認したい。[ロードマップ][roadmap]

### 7.3 ビルドできる環境と、動作確認済み環境

CIはWindows、Ubuntu、macOSの各x64/armを対象にビルドとテストを組む。ただしREADMEはmacOSのウィンドウ未実装や、実機確認範囲の制限も示している。6環境のCI成功を6環境のDAWでの動作保証と同じには扱えない。

READMEにはMSRV 1.95.0とあるが、現行CIとrust-toolchainは1.98.0を使う。manifestに `rust-version` の宣言や、1.95.0を専用に検証するCIは見つからなかった。最低Rust版を対外契約に含めるなら、記載と検証方法をそろえる余地がある。[README][readme]・[CI][ci]・[toolchain][toolchain]

## 8. Rust APIと拡張境界は、製品stateと分けて扱える

対外利用の案内があるのは `plugin-host` を中心とするVST3/CLAPホストライブラリである。`Plugin::load(path, id, context)`、scan、format、参照情報、共通イベント・parameter型を公開する。READMEは不安定と明記している。[利用案内][hosting]・[公開facade][host-lib]

主な境界は次のようになっている。

| 境界 | 公開される契約 |
| --- | --- |
| `plugin-host-api` | AudioConfig、buffer、event、ParamId/ParamInfo、HostContext、SubPluginMain/Processor |
| `plugin-host` | formatを隠すPlugin facade、Format、ClassInfo、PluginRef、ロード・scan |
| `subhost-adapter` | instance管理、slot割り当て、schedule、子state保全 |
| `audio-graph-engine` | Graph/NodeKind/compile/Engine、公開IR型や実行設定 |
| `audio-graph-plugin` | 外側製品、WrapperState、DAW識別子、固定スロット |
| `host-cli` | 開発用コマンド群。安定出力・引数仕様の約束はない |

main側とaudio processorを分離し、processorがネイティブ資源の寿命を保持する。HostContextはSend + Sync、processorはSend。tick、メタデータ再取得、inactive時のbus変更、時刻順・ブロック内・容量内の入力イベントなど、signature以外の呼び出し規約も公開APIの一部である。

これらはRustのソースAPIである。安定したC ABIや、別プロセス間の版付きwire protocol、第三者製ノードDLLを読み込むABIが公開されているわけではない。ノードtraitとcustom kernel traitsはcrate内の実装機構である。また `plugin-module` はネイティブ共有ライブラリの管理を指し、ユーザー作成サブグラフの公開保存形式を意味しない。[共通APIのtrait][traits]・[engineの公開項目][engine-lib]

Betaで製品の保存互換を約束しても、このRust API全体を同時に固定する必要はない。一方、外部Rust利用を本格的にサポートするなら、公開enumへのvariant追加、公開structへのfield追加、traitの変更も監視する必要がある。Cargoの互換性指針でもこれらは破壊になり得る変更として扱われる。[Cargoの指針](https://doc.rust-lang.org/cargo/reference/semver.html)

## 9. Git履歴には、形式・意味・APIそれぞれの破壊的変更がある

### 9.1 調べたタグ

以下の日付はGitのタグ作成日または参照先コミットの日時による。GitHub Releaseの公開日時ではない。注釈タグについても、表のhashはタグオブジェクトでなく参照先コミットを示す。

| タグ | 日付 | コミット |
| --- | --- | --- |
| v0.1.0-alpha | 2026-08-22 | `4834c05` |
| v0.1.1-alpha | 2026-08-22 | `165113a` |
| v0.1.2-alpha | 2026-08-26 | `21ea6a6` |
| v0.1.3-alpha | 2026-08-29 | `e349d27` |
| v0.1.4-alpha | 2026-09-02 | `a7e3ea1` |
| v0.1.5-alpha | 2026-09-04 | `240ae13` |
| v0.1.5-alpha-test | 同上 | 同上 |
| v0.1.6-alpha | 2026-10-25 | `68a8fe1` |

### 9.2 公開タグをまたいだ変更

| 変更・コミット | 初めて含む版 | 旧 → 新 | 互換性への影響・移行状況 |
| --- | --- | --- | --- |
| [Mixの単位変更](https://github.com/helgev-in-arcana/audio-graph/commit/c572f469ecc90a306b88cd8dae49156cd60ecb10)、8/26 | 0.1.3-alpha | gainsとgain入力を線形倍率 → dB | 同じJSONを異なる意味で読む。変換なし |
| [SlotOut削除](https://github.com/helgev-in-arcana/audio-graph/commit/f012144e63bca2b4feb065c2e66389777155a0e8)、8/26 | 0.1.3-alpha | SlotOut → 子parameterへの直接配線 | 旧ノードを動かす移行なし。現行ではUnknown保持 |
| [Expression削除](https://github.com/helgev-in-arcana/audio-graph/commit/5f354f76c26fcd04a564fd9849d8b29499c5b539)、9/2 | 0.1.4-alpha | 暗黙のDAW note状態 → NoteFollowへの明示note配線 | 旧ノード移行なし。一部expression種も対象外へ |
| [automationの正規化](https://github.com/helgev-in-arcana/audio-graph/commit/5ee498a7b24127fda562cf91835fbc37f62101a4)、9/25 | 0.1.6-alpha | 0～1をplainへ線形変換 → SetNormalizedでbackendへ渡す | 同じ制御値でも子固有の曲線によって音が変わり得る |
| [LFOのBeats構造化](https://github.com/helgev-in-arcana/audio-graph/commit/85dd6a5423156369e6afb3e2a8ff2d081f47fffa)、9/29 | 0.1.6-alpha | Beats(f64) → Beats{num,den,triplet} | 旧数値形の移行なし。現行でUnknownになることを再現 |
| [parameter周期の分離](https://github.com/helgev-in-arcana/audio-graph/commit/3c50da9c0cbbb9045f1b34a44b5249224d0d4a0d)、9/29 | 0.1.6-alpha | sub_block兼用 → param_resolution追加 | 旧値を継承せず欠落時32。旧sub_blockが32以外なら周期が変わる |

これらはコードとタグの前後関係から確認した変更である。個々の利用者の作品にどれだけ使われていたかは確認していない。

**Mixの新旧は、WrapperState単体では一意に判別できない。** 旧 `gains:[1.0,0.0]` は「等倍・無音」、現行は「+1dB・等倍」。型もフィールド名も同じで、当時の内側文書にwritten_byはなく、versionも1のままである。値だけで旧形式と決めつけると、新しい作品を誤変換する。

外側のnice-plug stateには当時も製品版のversionがあった。未再保存の公開版由来stateなら、0.1.2以前と0.1.3以降を判別する材料になる。現行nice-plugには外側stateを調べるfilter_state hookもあるが、AudioGraphはまだ移行に使っていない。一方、この変更前後の開発版はCargo版がともに0.1.2で、新版で再保存済みなら元の版情報も失われる。全データを自動判別できるわけではない。さらに、接続されたgain信号も単位が変わったため、静的な配列だけを変換しても不十分である。[旧nice-plugの保存・復元処理][nice-old-state]・[現行の復元hook呼び出し][nice-wrapper-state]

**Expressionは名前だけの置換ではない。** NoteFollowは明示されたnote streamを読む。旧Expressionのglobalなnote参照と異なり、Pressure/Tuning/Brightness等を同じ形で移行できる機能一式は現行にない。同時にkey系ノードも各note streamを読むように変わった。単純なvariant名のaliasでは元の意味にならない。

**LFOは識別できる旧形が残っている。** `{"Beats":2.0}` と新しいobjectは区別できるため、変換を追加する余地がある。ただし旧型は任意のf64を保存できた。現行UIで選べる分数へ丸めれば周期が変わるため、旧値をどの精度で保持するかも検討が必要になる。

**automationの正規化修正は、バグ修正と音の維持が衝突する例である。** 旧実装は20～20000Hzのplain範囲なら0.5を10010Hzへ線形変換した。新実装はVST3固有の正規化曲線上の0.5を使う。旧曲線の再現には子の写像も必要になり、JSONの構造移行だけでは扱い切れない。

### 9.3 初公開前や同一リリース内の変更

公開された旧alphaからの破壊と、開発途中の保存データの破壊は分ける必要がある。

| 例 | 位置づけ |
| --- | --- |
| [7dc4705](https://github.com/helgev-in-arcana/audio-graph/commit/7dc4705)、8/22：placeholder VST3/CLAP ID → 現行ID | 初回0.1.0-alphaより前。開発版作品には識別子変更だが、確認した公開タグはすべて現行ID |
| [49b9e7e](https://github.com/helgev-in-arcana/audio-graph/commit/49b9e7e)：KeySwitch/KeyParamの構造変更 | ノード導入と変更がともに0.1.3開発期間内 |
| [85dd6a5](https://github.com/helgev-in-arcana/audio-graph/commit/85dd6a5)：MidiDelayをtime/beats(bool) → seconds/beats(構造体)/syncへ | MidiDelay自体が0.1.6開発期間で初追加。LFOの同コミット変更とは公開版への影響が違う |
| [b131fd9](https://github.com/helgev-in-arcana/audio-graph/commit/b131fd9)：単純Tremolo削除 | 導入・削除とも0.1.6開発期間内。現行AudioTremolo/MidiTremoloとは区別 |

### 9.4 互換性を保った変更もある

| コミット・初出 | 保ったもの | 今後に使える方法 |
| --- | --- | --- |
| [c311ce0](https://github.com/helgev-in-arcana/audio-graph/commit/c311ce0) / 0.1.2 | NodeKindのRust構造をstruct variantからnewtypeへ変えてもJSONを維持 | 実装上の型構造と保存表現を分けて判断する |
| [32d4f19](https://github.com/helgev-in-arcana/audio-graph/commit/32d4f19) / 0.1.3 | UI表示名を整理しても保存variant名は維持 | 表示名の変更をデータ名へ伝播させない |
| [ce7485f](https://github.com/helgev-in-arcana/audio-graph/commit/ce7485f) / 0.1.3 | 出力バス表示の縮約と同時にLink番号を移行 | 構造と参照を一緒に変換する |
| [3a77fe5](https://github.com/helgev-in-arcana/audio-graph/commit/3a77fe5) / 0.1.3 | Switchのoff/on/thresholdを同義のvalues/thresholdsへ | 旧構造を読む専用の変換型を用意する |
| [0650a44](https://github.com/helgev-in-arcana/audio-graph/commit/0650a44)、[6ba6b6a](https://github.com/helgev-in-arcana/audio-graph/commit/6ba6b6a) / 0.1.6 | ロード不能の子の参照・state・配線 | 一時的な利用不能を削除と扱わない |
| [d696aea](https://github.com/helgev-in-arcana/audio-graph/commit/d696aea) / 0.1.6 | 読めない文書全体の保持 | 明示的な置換まで元データを残す |
| [ac14db5](https://github.com/helgev-in-arcana/audio-graph/commit/ac14db5) / 0.1.6 | ports再発見時の接続先 | インデックスの移動を役割で対応づける |
| [193aaf6](https://github.com/helgev-in-arcana/audio-graph/commit/193aaf6) / 0.1.6 | 読めないconfigの退避 | 再生成可能なcacheとユーザー設定を分ける |
| [dcafc48](https://github.com/helgev-in-arcana/audio-graph/commit/dcafc48) / 0.1.6 | 未知ノードのJSON保持と新版警告 | 実行不能でも復旧に必要なデータを残す |

0.1.5の復元処理では、Graphのdeserializeが失敗しても既定patchを採用して再保存する経路があった。0.1.6の文書保持・Unknown保持は、こうしたデータ損失を減らす改善である。ただし、新版にある救済処理を過去バイナリへ遡って適用することはできない。新しい作品を旧alphaで開いて再保存する経路は別に扱う必要がある。

### 9.5 Rust APIと実行意味の変更

Rust APIの変更には、[ce21bb5](https://github.com/helgev-in-arcana/audio-graph/commit/ce21bb5)のactivate戻り値 `Box<dyn SubPluginProcessor> → Processor` とmain側deactivateの削除、[c350348](https://github.com/helgev-in-arcana/audio-graph/commit/c350348)のnote dialect文字列列からflagsへの変更がある。いずれも0.1.6で初めて公開タグに入る。

保存責務を移した[2ecfddc](https://github.com/helgev-in-arcana/audio-graph/commit/2ecfddc)ではWrapperStateがadapterから製品側へ移った。IRとdyn実行の導入ではProgramのClone/PartialEq等やIR variantが変わったことをADR自身が記録している。[実行方式のADR][adr]

また、[1842a29](https://github.com/helgev-in-arcana/audio-graph/commit/1842a29)は競合laneの仲裁、[34ed5c7](https://github.com/helgev-in-arcana/audio-graph/commit/34ed5c7)はVST3補間のheld pointを修正した。後者はholdするはずの値が次の点へrampし、DAW block境界によってその長さが変わる問題への修正である。こうした変更は保存形を変えなくても、同じ作品の出力を変え得る。

## 10. 互換性の基準は最初のBetaに置く

利用者の指定により、v0.1.*からの移行は保証対象にしない。第9節で挙げた変更をすべて救済する実装は不要である。ここで残すべき教訓は、同じ種類の変更をBeta後に行うときの扱いである。

- Mixの例から、保存契約には型だけでなく単位と接続入力の意味も含める。
- LFOの例から、編集しやすいRust型への変更と、保存形式の変更を別に扱う。
- 子state消失の例から、保存データの所有を現在実行できるものから切り離す。
- ports更新の例から、接続先の同一性と配列番号を分ける。
- Unknownを許す往復テストの例から、データ保持と具体的な機能としての復元を別に検証する。

[Beta以降の構造案](design-notes.md)では、文書を正本にする所有構造、安定した端点ID、文書契約版、ノード内の変換処理、未対応文書の保持を提案している。Rust API・CLI・内部IRまで同時に安定化する案は採っていない。

SemVerは0.y.zを初期開発とし、pre-releaseは不安定であり得ると定義する。Betaという名前だけで作品の互換性維持範囲が決まるわけではないため、最初のBetaから何を守るかを製品の約束として明記する。[SemVer仕様](https://semver.org/spec/v2.0.0.html)

## 11. 現在のテストが守るものと、足りないもの

既存テストは単一子から複数子への移行、古いLink名、子の欠落・復帰、ports変化、全文書の保持、Unknown保持、不正config退避などを検証している。復旧の基礎はある。

一方、`golden.rs` の「全kind」fixtureは13ノードで、現在の既知29種類を網羅していない。さらに旧LFOをUnknownとして往復できるので、保存JSONの比較だけでは実行互換を検出できない。

| 検証対象 | 現状 | Betaへ向けた追加案 |
| --- | --- | --- |
| JSON往復 | あり | 未知field、付随stateを含めて保持範囲を検査 |
| 過去ノードの読込 | 一部literal fixtureあり | Beta以降の保証対象ではUnknown数0と具体的なkindをassert |
| 接続 | role変更と復帰のテストあり | Betaで公開したportの意味・gain単位を固定 |
| 音・MIDI | 現行動作のテスト群あり | Beta以降の代表入力と出力を固定。音は許容誤差、eventは順序・時刻を指定 |
| DAW識別子 | ソースに定数あり | bundleからのclass/parameter/bus列挙を固定 |
| 旧DAWプロジェクト | CI実行の形を確認できず | 代表DAWで旧Beta保存→新版再生→再保存→再起動 |
| Rust API | 同一workspace内のビルド | 安定対象を決める場合だけ、外部利用側のcompile検査 |
| OS・GUI | 6環境CI、fixture、Xvfb等 | サポート対象DAWでの実機確認と区別して記録 |

古いfixtureを新しい形へ書き換える運用は避けたい。SlotOut削除時には互換fixtureのSlotOutもMathへ置き換えられていた。保証対象のBeta以降では、旧fixtureを固定し、新形式のfixtureを別に追加すれば、何を移行できなくなったかが残る。

CIはformat/clippy、fixture build、workspace test、headless engine testを実行し、mainではrelease buildとbundleも検査する。release workflowはタグのmain所属、対象commitの成功CI、Cargo版との整合を確認する。ただし、これらは「互換性を調べるテストが存在する範囲」でしか検出できない。実プラグインを使う一部のテストは環境変数に依存し、未指定なら処理を省略する。[CI][ci]・[release][release-ci]・[実プラグインテスト][real-tests]

## 12. 調査範囲、実行結果、再調査の方法

### 12.1 今回確認した範囲

shallowではないローカル履歴を使用し、HEADの祖先489コミットを対象に、ログ検索、該当ファイルの履歴、主要差分、タグの包含関係を調べた。最初の祖先は2026-08-19、対象HEADは2026-10-25である。489個すべての差分を逐語監査したという意味ではない。

旧版のコードと現行readerを照合し、重要な保存構造は現行の実行probeでも確認した。利用者の実作品、過去版bundleを使うDAW比較、全第三者プラグイン、OSをまたいだstate移送は未検証である。GitHub Releaseの公開日時・配布された個々のbinaryとの一致、外部Rust利用の実績も今回の確認範囲には含めない。

したがって、本文の「破壊的変更」は構造・意味・呼び出し互換性の判定であり、実際の被害件数を示すものではない。

### 12.2 今回の実行確認

| 実行 | 結果 |
| --- | --- |
| engineの `golden` | 18件成功 |
| engineの `port_refresh` | 3件成功 |
| pluginの `state_reload` | 6件成功 |
| settingsの `config` / `unreadable_config` | 各1件成功 |
| 一時的なengine調査probe | 旧LFO/Expression/SlotOutのUnknown化、未知field削除、Mix値の無変換を確認 |
| 一時的なwrapper調査probe | Unknown Pluginのkind保持、子state 1→0、未知field削除、written_by上書きを確認 |
| graphのない旧stateの調査probe | 復元不能の子の参照・stateが1個から0個になることを確認 |

最初の複数package一括実行ではsettingsの初回保存テストが失敗した。TEMP/TMPをworkspace内の専用ディレクトリへ向けた再実行では、設定の2テストとも成功した。この差から実行環境の一時領域に依存する失敗と考えられるが、OSレベルの失敗原因までは特定していない。

一時probeは結果確認後に削除し、製品コードと既存テストは変更していない。本資料とBeta以降の構造案を成果物として残した。

### 12.3 再確認の手順

```powershell
git rev-parse HEAD
git rev-parse --is-shallow-repository
git rev-list --count HEAD
git tag --list --sort=version:refname
git log --oneline --all --grep='compat\|migrat\|state\|serial\|slot\|wire'
git show c572f46
git show 5f354f7
git show 85dd6a5
git tag --contains 85dd6a5
git show v0.1.5-alpha:crates/audio-graph-engine/src/nodes/lfo.rs

cargo test --locked -p audio-graph-engine --test golden --test port_refresh
cargo test --locked -p audio-graph-plugin --test state_reload
cargo test --locked -p audio-graph-settings --test config --test unreadable_config
```

wrapperのstate_reloadはテスト用CLAPのビルド成果物を必要とする。手元にない場合はCIと同様に `cargo build --workspace --locked` を先に行う。

旧LFOの最小再現は、次のkindを現行NodeKindでdeserializeし、`Unknown` であることと元JSONが戻ることを確認する操作である。

```json
{
  "Lfo": {
    "waveform": "Triangle",
    "rate": { "Beats": 2.0 },
    "phase": 0.25,
    "depth": 0.5,
    "offset": 0.5
  }
}
```

付随stateの再現は、正常に保存した子1個のWrapperStateを使い、Graph側の `kind.Plugin.ports` だけを文字列など読めない型へ置き換え、同じwrapperへ再ロードする。再保存結果のGraphとsub_pluginsを別々に比較する。第三者プラグインなしでも、リポジトリのCLAP fixtureで再現できる。


## 付録A. 現行29ノードの保存フィールド

下表の項目は、特記がなければdeserialize時に必須である。RustのDefault実装や新規ノードの初期値があっても、serdeのdefault指定がなければJSONの欠落時には適用されない。必須項目の欠落や型不一致は、外側のUnknownへ移る原因になる。

表中のf64/u32等はRust型、Vecは配列、Optionは省略可能な値を表す。表示名と保存kindは一致しない場合がある。

| 保存kind | フィールド | 欠落時・特別な規則 |
| --- | --- | --- |
| Constant | value: f64 | なし |
| SlotIn | slot: usize | なし |
| Lfo | waveform: Waveform、rate: Rate、phase/depth/offset: f64 | なし |
| NoteFollow | what: Follow | なし |
| EnvelopeFollower | detect: Detect、attack/release: f64（秒） | なし。RustのDefaultの値は欠落時には使わない |
| Math | op: MathOp、b: f64 | なし |
| RangeMap | in_lo/in_hi/out_lo/out_hi: f64、clamp: bool | なし |
| Switch | values/thresholds: Vec<f64> | 旧off/on/threshold変換あり。空のobjectも1値のSwitchになる |
| AudioIn | bus: usize、channels: u16 | なし |
| AudioOut | bus: usize、channels: u16 | なし |
| NoteIn | なし | JSONは文字列 `"NoteIn"` |
| Plugin | instance: usize、ports: PluginPorts | 両方必須。ports内の項目はdefaultあり |
| DelayWrite | line: u32、ty: PortType | なし |
| DelayRead | line: u32、ty: PortType、max_time/time: f64（秒） | なし |
| Mix | channels: u16、inputs: u8、gains: Vec<f64>（dB） | gains欠落は空。不足分は実行時0dB |
| Gate | channels: u16、threshold: f64、invert: bool、fade_in_ms/fade_out_ms: f64 | fadeの欠落は各5ms |
| AudioMath | channels: u16、op: AudioMathOp | channels欠落は2、op欠落はRemoveDc |
| NoteGate | threshold: f64、invert: bool | なし |
| KeySwitch | mode: KeySwitchMode、keys: Vec<u8>、mute_keys: bool | mute_keys欠落はtrue |
| KeySplit | splits: Vec<u8> | なし |
| KeyParam | mode: KeyParamMode、keys: Vec<u8>、values: Vec<f64>、mute_keys: bool | values欠落は空、mute_keys欠落はtrue |
| NoteMute | keys: Vec<u8> | なし |
| NoteFilter | channels/controllers: Vec<u8>、channel_mode/controller_mode: FilterMode | 全項目必須 |
| NoteMerge | inputs: u8 | 欠落は2 |
| MidiDelay | seconds: f64、beats: Beats、sync: bool | 全項目必須。旧time/boolean beatsの移行なし |
| MidiTremolo | mode/rows/stop_key/share（TremoloKeys）、mute_keys: bool | 全項目必須。TremoloKeysを同じ階層に展開 |
| AudioTremolo | channels: u16、mode/rows/stop_key/share、fade_in_ms/fade_out_ms: f64 | 全項目必須。Gateと異なりfade欠落時の補完なし |
| ParamToCc | channel: u8、cc: u8 | なし |
| CcIn | cc: u8、channel: Option<u8>、initial: f64 | channel欠落/nullはNone、全channelを対象 |

個別の定義は[ノード実装ディレクトリ][node-dir]、variantの列挙は[NodeKind][node-kind]を参照。

ネストする型と保存enumの綴りも契約に含まれる。

| 型 | JSON表現・意味 |
| --- | --- |
| Rate | `{"Hz":数値}` または `{"Beats":Beats}` |
| Beats | num: u32、den: u32、triplet: bool。tripletのみ欠落時false |
| Ratio | first: u32、second: u32 |
| TremoloKeys | mode: KeySwitchMode、rows: Vec<TremoloRow>、stop_key: u8、share: Ratio |
| TremoloRow | key: u8、step: Beats |
| Waveform | Sine / Triangle / Saw / Square / Random |
| Detect | Peak / Rms |
| Follow | Velocity / Gate / KeyTrack / HeldKeys |
| MathOp | Add / Subtract / Multiply / Min / Max / Curve |
| AudioMathOp | RemoveDc / Invert / Rectify / Multiply |
| KeySwitchMode | Hold / Select / Toggle |
| KeyParamMode | Select / Toggle |
| FilterMode | Keep / Drop |
| PortType | `"Param"`、`"Note"`、`{"Audio":{"channels":数値}}` |

この表のenumは、そのRust enumをserdeで保存する綴りである。UIの表示語に合わせて変更すると保存形式も変わる。[parameter側のenum][op]・[audio側のenum][audio-op]・[PortType][port]

TremoloKeysのflattenにより、たとえばMidiTremoloは次の形になる。`keys` という親objectはない。

```json
{
  "MidiTremolo": {
    "mode": "Hold",
    "rows": [
      {"key": 24, "step": {"num": 1, "den": 4, "triplet": false}}
    ],
    "stop_key": 23,
    "share": {"first": 1, "second": 1},
    "mute_keys": true
  }
}
```

Switchの旧形変換は、新しいvaluesが非空なら新形を優先する。空ならoffとonが両方あるときに2値へ変換し、threshold欠落は0.5。それ以外はvalues=[0.0]、thresholds=[]になる。保存時は新形だけを書く。このように「読めた」ときにも、補完・変換の規則まで確認する必要がある。[SwitchWire][switch]

[readme]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/README.md#L61
[cli]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/host-cli/README.md#L21
[params]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/params.rs#L14
[lock]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/Cargo.lock#L1227
[state]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/state.rs#L13
[restore]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/plugin.rs#L177
[default-patch]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/shared.rs#L935
[graph]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/graph.rs#L27
[keyparam-test]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/tests/hybrid_keyparam.rs#L144
[node-kind]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/mod.rs#L359
[mix]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/mix.rs#L15
[lfo]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/lfo.rs#L13
[beats]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/beats.rs#L11
[switch]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/switch.rs#L43
[plugin-node]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes/plugin.rs#L15
[graph-refresh]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/graph.rs#L373
[ports-test]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/tests/port_refresh.rs
[child-state]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/subhost-adapter/src/state.rs#L13
[candidates]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/plugin-scan/src/candidates.rs#L26
[vst-state]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/vst3-host/src/plugin.rs#L711
[clap-state]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/clap-host/src/plugin.rs#L796
[host-state]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/subhost-adapter/src/host.rs#L682
[slots]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/subhost-adapter/src/slots.rs#L19
[store]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/shared.rs#L1115
[reload-tests]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/tests/state_reload.rs#L277
[golden]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/tests/golden.rs#L519
[ownership]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/shared.rs#L668
[unload]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/subhost-adapter/src/host.rs#L329
[classes]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/lib.rs#L57
[cargo]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/Cargo.toml#L23
[release-ci]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/.github/workflows/release.yml
[config]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/config.rs#L12
[events]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-plugin/src/plugin.rs#L743
[settings]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-settings/src/lib.rs#L56
[catalogue]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/plugin-scan/src/catalogue.rs#L45
[limits]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/ir/mod.rs#L62
[schedule]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/subhost-adapter/src/schedule.rs#L30
[roadmap]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/docs/roadmap.md
[ci]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/.github/workflows/ci.yml
[toolchain]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/rust-toolchain.toml
[hosting]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/docs/xplatform-plugin-hosting.md
[host-lib]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/plugin-host/src/lib.rs#L47
[traits]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/plugin-host-api/src/traits.rs#L39
[engine-lib]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/lib.rs#L35
[adr]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/dev/adr/2026-10-17_ir-dyn-hybrid-execution/README.md#L42
[real-tests]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/vst3-host/tests/real_plugins.rs#L25
[node-dir]: https://github.com/helgev-in-arcana/audio-graph/tree/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/nodes
[op]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/ir/op.rs
[audio-op]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/ir/audio_op.rs#L279
[port]: https://github.com/helgev-in-arcana/audio-graph/blob/68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c/crates/audio-graph-engine/src/port.rs#L14
[nice-state]: https://docs.rs/crate/nice-plug-core/0.4.2/source/src/plugin/state.rs#11
[nice-wrapper-state]: https://docs.rs/crate/nice-plug/0.4.2/source/src/wrapper/state.rs#42
[nice-hash]: https://docs.rs/crate/nice-plug/0.4.2/source/src/wrapper/util.rs#34
[nice-clap]: https://docs.rs/crate/nice-plug/0.4.2/source/src/wrapper/clap/wrapper.rs#3100
[nice-old-state]: https://docs.rs/crate/nice-plug/0.3.0/source/src/wrapper/state.rs#85

