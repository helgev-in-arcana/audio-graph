# AudioGraph の設計点検

比較元は `e4d4aed`。ワークスペース内の16クレートと `xtask` を対象に、コンパイル、再生、子プラグインの寿命、保存・復元、画面更新を追った。外部依存については、同梱の `nice-plug` とデータを受け渡す箇所を確認した。`plugin-host` の公開API、ノードの型ID、保存形式は維持している。

## 先に確認したい変更

| 変更 | 確認したこと |
|---|---|
| `8f9bc5d` [インスタンスの破棄](../crates/subhost-adapter/tests/contracts.rs#L93) | 64ビット環境で範囲外の `unload(1usize << 32)` がインスタンス0の割り当てを消していた。変換前に範囲を検査する。 |
| `a51711a` [Mixのバッファ再利用](../crates/audio-graph-engine/src/compile/audio.rs#L396) | 同じ入力を3行で読むMixを4段つないだ例で、確保数が5本から2本に減った。入力と書き込み先は重ならない。 |
| `47bf016` [子の追加](../crates/audio-graph-plugin/tests/graph_lifecycle.rs#L17) | エディタから追加したときの実行プログラムの公開と状態取得を1回にした。 |
| `e61c4f8` [入力バス](../crates/audio-graph-plugin/tests/audio_path.rs#L47) | メイン入力がないレイアウトでも、出力用バッファを入力として読まず、サイドチェインをバス1に保つ。 |
| `1247bc4` [スロット変更](../crates/audio-graph-plugin/tests/layout_validation.rs#L170) | 配線が循環している間は直前の実行プログラムで音を出し、割り当てを保存して次の正常なコンパイルで反映する。同じ宛先の再指定だけでは子を再起動しない。 |
| `dbd7c05` [開発用の子](../crates/host-cli/tests/nest.rs) ・ `8ab1315` [live](../crates/host-cli/src/main.rs#L3190) | 初回起動前にVST3ホストが状態を読んでも、未編集の初期文書には `AUDIO_GRAPH_SUB` の指定が反映される。`live` は有効範囲のLFOを −40〜0 dB に変換する。 |

その他の主な整理は、[コンパイル時のポート解決と実行順](../crates/audio-graph-engine/src/compile/mod.rs#L114)、[イベントの時刻順マージ](../crates/subhost-adapter/src/host.rs#L779)、[保存時の世代・版の照合](../crates/audio-graph-plugin/src/shared.rs#L1686)、[一覧更新時のキャッシュ再利用](../crates/plugin-scan/src/catalogue.rs#L177)。

## 規格と寿命に関わる保留案

特に優先したいのは、VST3の非アクティブバスとエディタのスキャン。どちらも外部コードを呼ぶ条件や順序に影響する。

| 箇所 | 問題 | 改善案と確認条件 |
|---|---|---|
| [VST3の非アクティブバス](../crates/vst3-host/src/plugin.rs#L1193) | 通常処理でも未接続のバスを0チャンネル、配列をnullにしている。[AudioBusBuffers](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstaudioprocessor.h#L172-L183)は非アクティブ時も実際の幅と配列を要求する。[nice-plug](../vendor/nice-plug/src/wrapper/util/buffer_management.rs#L279)で入力ポインタとバッファ長の警告を変更前後に確認した。 | 幅・有効状態・利用側の配線を分ける。ポインタの各要素を参照する実装に備え、無音入力・破棄出力用の実バッファを用意する。モノ／ステレオ、途中の補助バス、可変長ブロックを検証する。 |
| [エディタのスキャン](../crates/audio-graph-plugin/src/editor.rs#L219) | 画面は結果の受信側だけを持ち、スキャン用スレッドの終了を確認できない。Windowsの既定の検索先を使うと、終了ログ後もCLIが残る事象が1回あった。検索先が空、同梱2本、初期化を3秒遅らせた同梱1本では再現せず、原因は未確定。 | DAWが開いたままの状態で画面終了、親DLL解放、検索終了の順序を確認する。別プロセスでの検索ならモジュールごとに制限時間を設けられるが、配布物が増える。 |
| [VST3の初期化](../crates/vst3-host/src/plugin.rs#L167) | コンポーネント初期化成功後、プロセッサ取得や別コントローラ初期化で失敗すると、`Vst3Instance` が作られず、コンポーネントの `terminate` を通らない。 | 初期化に成功したオブジェクトだけを直後から管理する。[IPluginBase](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/base/ipluginbase.h#L36-L45)に従い、自身の初期化に失敗した側は解放だけ行う。兼用コントローラも含めて呼び出し回数を検査する。 |
| [VST3のサイズ変更](../crates/vst3-host-view/src/frame.rs#L67) | `resizeView` が成功を返した後、[次の更新](../crates/vst3-host-view/src/editor.rs#L131)で `onSize` を呼ぶ。[IPlugView](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/gui/iplugview.h#L89-L110)はサイズが変わる場合に同一の呼び出し内での通知を求める。 | 要求元と矩形を検証し、変更時に同期で応答する。`attached` 中の再入、同サイズ要求、ユーザー操作時の制約を分けて試す。 |
| [CLAPの遅延通知](../crates/clap-host/src/plugin.rs#L432) | 保留した通知を処理する時点ですでに非アクティブだと、[latency.get](https://github.com/free-audio/clap/blob/main/include/clap/ext/latency.h#L9-L20)を呼べる期間を外れる。 | 非アクティブなら次の有効化時の取得に任せる。稼働中に変更を通知する既存実装への対応と、親への遅延通知のタイミングを確認する。 |
| [CLAPの画面終了](../crates/clap-host/src/host.rs#L555) | `closed` の `was_destroyed` を捨て、[破棄時](../crates/clap-host/src/gui.rs#L219)は常に `hide` と `destroy` を試みる。高速に開き直すと古い終了要求を区別できない。 | 終了理由と画面の世代を保持する。破棄済みでも[規格の確認応答](https://github.com/free-audio/clap/blob/main/include/clap/ext/gui.h#L216-L221)として `destroy` は必要。二重破棄と再オープン直後の誤終了を検査する。 |

## 公開APIの調整で簡単になる箇所

| 境界 | 問題 | 小さく始める案と影響 |
|---|---|---|
| [Plugin::load_as](../crates/plugin-host/src/plugin.rs#L82) ・ [scan_module_as](../crates/plugin-host/src/scan.rs#L69) | 列挙用のモジュールを手放してから生成用に再度開く。CLAP側ではクラスをもう一度探す。 | 列挙と生成を同じモジュールハンドルで行えるようにする。[CLAPの初期化と終了の対](https://github.com/free-audio/clap/blob/main/include/clap/entry.h#L47-L68)と [VST3で再ロード時に変わり得るクラス](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/base/ipluginbase.h#L61-L68)を考慮し、ハンドルの寿命とスレッドを明示する。 |
| [SubPluginMain の定期処理](../crates/plugin-host-api/src/traits.rs#L98) | [親のtick](../crates/audio-graph-plugin/src/tick.rs#L120)が子の `tick` と `refresh_metadata` を順に呼び、[CLAP](../crates/clap-host/src/plugin.rs#L618)と [VST3](../crates/vst3-host/src/plugin.rs#L584)が再び `tick` する。 | 一度の呼び出しで保留要求を処理し、更新結果を返す入口を用意する。処理中に届く要求と再試行を保留できるようにし、`NeedsDeactivation` を維持する。 |
| [音声・イベントの検証](../crates/plugin-host-api/src/traits.rs#L216) | [CLAP](../crates/clap-host/src/plugin.rs#L1287)と [VST3](../crates/vst3-host/src/plugin.rs#L1075)が同じ時刻順・ブロック範囲の検査をしている。 | 検証済みイベント列を借用する型を検討する。空ブロックや容量超過時の無音化と未送信の編集の扱いは維持する。処理トレイトの変更は全呼び出し元に及ぶ。 |
| [音声バスの役割](../crates/plugin-host-api/src/params.rs#L297) | `IoLayout` は先頭をメインとみなす。[CLAP側の互換処理](../crates/clap-host/src/plugin.rs#L1592)も先頭ならメインとするので、明示指定と推定を区別できない。 | [CLAPのメイン指定](https://github.com/free-audio/clap/blob/main/include/clap/ext/audio-ports.h#L21-L26)と [VST3のバス種別](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstcomponent.h#L74-L95)をポート番号と共に保持する。既存プロジェクトの配線は従来の割り当てを維持する。 |
| [ノート入力](../crates/plugin-host-api/src/traits.rs#L143) | 形式の和集合と終了通知ポートの別配列では、個々の入力で何を送れるか分からない。 | [CLAPのポート定義](https://github.com/free-audio/clap/blob/main/include/clap/ext/note-ports.h#L16-L37)に沿って対応形式・推奨形式・[発音終了通知](https://github.com/free-audio/clap/blob/main/include/clap/events.h#L59-L71)をポートごとに返す。VST3の代替処理とイベント変換の見直しが伴う。 |
| [PluginRef](../crates/plugin-host/src/scan.rs#L41) ・ [Binding](../crates/subhost-adapter/src/slots.rs#L29) | パスと表示名を持つ参照が複製される一方、アダプタ単体の照合キーは形式を含まない。製品側が形式とIDを照合している。 | 形式とIDを組にした識別子を共有し、パスと名前は参照で渡す。構造体リテラルや保存データとの変換が変わるため、同じIDの異形式と移設済みファイルを検証する。 |

## 製品とエンジンの保留案

- [Param → CC](../crates/audio-graph-engine/src/engine/notes.rs#L250) はノートを出力に渡しても、後段が読む押鍵状態を更新しない。`NoteIn → ParamToCc → NoteFollow(Gate)` に鍵盤の60と64を入力すると、変更前後ともゲートは0のまま。直結では1になる。比較用の環境で `Emit` にも [押鍵状態の更新](../crates/audio-graph-engine/src/engine/notes.rs#L425)を加えると、両鍵を離すまで1を保てた。修正する場合は全ノート操作の末尾に更新を集め、既存パッチでゲートやキー操作が新たに反応することを確認する。
- [MainState](../crates/audio-graph-plugin/src/shared.rs#L101)の公開フィールドを直接変更すると、音声への反映、画面の世代更新、保存のいずれかを飛ばせる。読み取り用の窓口と編集操作を分け、差し替え失敗時の復帰までを1操作に含める。直接操作しているテストと組み込み側に移行が必要になる。
- [NodeKind と分岐](../crates/audio-graph-engine/src/nodes/mod.rs#L342)、[保存用の登録](../crates/audio-graph-engine/src/nodes/persistence.rs#L194)、[追加メニュー](../crates/audio-graph-engine/src/nodes/mod.rs#L621)に同じ種類の一覧がある。まず登録漏れの検出を1か所に集める。宣言をまとめる場合は `NoteIn`、製品側で状態を持つ `Plugin`、UIなしビルドの扱いを先に決める。

## 維持した規格上の違いと検証範囲

- CLAPでは [init失敗時のdestroy](https://github.com/free-audio/clap/blob/main/include/clap/plugin.h#L41-L51)、[flushとprocessの排他](https://github.com/free-audio/clap/blob/main/include/clap/ext/params.h#L276-L285)、[宣言ポート数](https://github.com/free-audio/clap/blob/main/include/clap/process.h#L41-L49)と [無効ポートのバッファ](https://github.com/free-audio/clap/blob/main/include/clap/ext/audio-ports-activation.h#L11-L18)を維持した。[VST3のパラメータキュー](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstparameterchanges.h#L32-L49)は点間を直線で結ぶので、値を保持するCLAPと補間処理を分けた。
- Windows x64で同梱のテスト用プラグインを使い、両形式の状態復元、経路、ブロック長、エディタの起動と終了を検証した。実DAWと他OSの互換性は未確認。15ライブラリのRustdocで公開宣言、メソッド、トレイト実装が比較元と一致した。
- ワークスペースのDebug、Release、全機能有効の各構成で697件、UIなしのエンジンで290件が通った。同梱CLAP・VST3を明示して、通常は外部プラグインがないと処理を省くテストも実行した。ノード型の台帳は29件で変更なし。ローカルのリリースタグから照合できた保存例は0件で、リポジトリの保存例はワークスペースのテストで確認した。
- 親と子の形式を組み合わせた4通りで状態の復元を確認した。Release版の直列接続では、両形式とも基準経路との最大サンプル差は0だった。
- ネイティブ版のCLIでは、比較元と同じ19ケースで終了コードと出力が一致した。実行時刻と比較用ディレクトリ名は除外した。VST3のバッファ警告も比較に含めた。
- 比較用コピーで、非アクティブなVST3バスの幅を取得し、無音入力と破棄用出力を確保した。Debug版で `aux`、`delay`、`follow`、`outbus`、`tremolo` の警告は合計3,337件から0件になり、対照を含む9ケースで警告以外の出力は一致した。外部プラグインが受け取るバスの内容と必要メモリが変わるため、この案は保留した。
- 検索専用のテストモジュールの初期化を3秒遅らせ、1秒で画面を閉じると、CLAP・VST3ともに検索開始後、完了ログやキャッシュ保存を待たずにプロセスが正常終了した。VST3で5秒待った場合には検索終了と保存を確認できた。

## 変更前後の計測

- [hybrid_audio_note](../crates/audio-graph-engine/examples/hybrid_audio_note.rs#L306) の62条件と [hybrid_keyparam](../crates/audio-graph-engine/examples/hybrid_keyparam.rs#L154) の90条件でチェックサムが一致した。前者ではイベント件数も一致した。Windows x64、Release、48 kHz、各21標本。比較元、変更後、変更後、比較元の順で実行した。
- `hybrid_keyparam` の5種類で命令数・レジスタ数は同じで、コンパイルと破棄の所要時間の中央値は約27〜37%短くなった。再生中の処理時間は条件による。例として `note_filter` の512フレーム・解像度1では、イベントが密なときは1ブロック30.9〜31.1 µsから26.7 µsに、無入力時は21.8〜22.1 µsから22.2〜22.3 µsになった。
- 一覧更新の比較では、各4クラスの模擬モジュール1,600件をすべてキャッシュに一致させた。WindowsのReleaseビルドで2回の準備後に7回ずつ測り、順番を入れ替えた2組の中央値は `c6c0fcc` の直前が312・316ms、直後が248・258ms。検索、ファイルの読み書きを含み、実プラグインのロード時間は含まない。64、512、1,600件のすべてでキャッシュの内容がバイト単位で一致した。
