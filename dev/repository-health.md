# AudioGraph の設計点検

比較元は `e4d4aed`。ワークスペース内の16クレートと `xtask` を対象に、コンパイル、再生、子プラグインの寿命、保存・復元、画面更新を追った。外部依存については、同梱の `nice-plug` とデータを受け渡す箇所を確認した。初回点検の区切りは `0bd37b2`。その後にホストの規格対応と公開APIの整理を行った。ノードの型IDとプロジェクトの保存形式は維持している。

## 先に確認したい変更

| 変更 | 確認したこと |
|---|---|
| `8f9bc5d` [インスタンスの破棄](../crates/subhost-adapter/tests/contracts.rs#L93) | 64ビット環境で範囲外の `unload(1usize << 32)` がインスタンス0の割り当てを消していた。変換前に範囲を検査する。 |
| `a51711a` [Mixのバッファ再利用](../crates/audio-graph-engine/src/compile/audio.rs#L396) | 同じ入力を3行で読むMixを4段つないだ例で、確保数が5本から2本に減った。入力と書き込み先は重ならない。 |
| `47bf016` [子の追加](../crates/audio-graph-plugin/tests/graph_lifecycle.rs#L17) | エディタから追加したときの実行プログラムの公開と状態取得を1回にした。 |
| `e61c4f8` [入力バス](../crates/audio-graph-plugin/tests/audio_path.rs#L85) | メイン入力がないレイアウトでも、出力用バッファを入力として読まず、サイドチェインをバス1に保つ。 |
| `1247bc4` [スロット変更](../crates/audio-graph-plugin/tests/layout_validation.rs#L170) | 配線が循環している間は直前の実行プログラムで音を出し、割り当てを保存して次の正常なコンパイルで反映する。同じ宛先の再指定だけでは子を再起動しない。 |
| `dbd7c05` [開発用の子](../crates/host-cli/tests/nest.rs) ・ `8ab1315` [live](../crates/host-cli/src/main.rs#L3178) | 初回起動前にVST3ホストが状態を読んでも、未編集の初期文書には `AUDIO_GRAPH_SUB` の指定が反映される。`live` は有効範囲のLFOを −40〜0 dB に変換する。 |

その他の主な整理は、[コンパイル時のポート解決と実行順](../crates/audio-graph-engine/src/compile/mod.rs#L114)、[イベントの時刻順マージ](../crates/subhost-adapter/src/host.rs#L796)、[保存時の世代・版の照合](../crates/audio-graph-plugin/src/shared.rs#L1676)、[一覧更新時のキャッシュ再利用](../crates/plugin-scan/src/catalogue.rs#L177)。

## 規格と寿命の修正

| 箇所 | 変更・検証 |
|---|---|
| [VST3の未接続バス](../crates/vst3-host/src/plugin.rs#L1270) | [配置交渉](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstaudioprocessor.h#L251-L278)には未接続バスの配置を含め、処理時は [AudioBusBuffers](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstaudioprocessor.h#L172-L183) に宣言どおりのチャンネル数とポインタ配列を渡す。音声処理を始める前に、無音入力と破棄出力を別々に確保する。最大512フレームなら未接続ステレオ1バスにつき4 KiBとポインタ配列が必要。 |
| [VST3の初期化](../crates/vst3-host/src/plugin.rs#L952) | [IPluginBase](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/base/ipluginbase.h#L36-L45)に従い、初期化に成功したオブジェクトだけを終了処理の対象にする。別コントローラの初期化失敗時にも、コンポーネントの `terminate` が1回呼ばれることを[検査](../crates/vst3-host/tests/contracts.rs#L20)した。 |
| [VST3の画面サイズ](../crates/vst3-host-view/src/frame.rs#L41) | [IPlugView](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/gui/iplugview.h#L89-L110)に合わせ、変更時は `resizeView` から戻る前に `onSize` を呼ぶ。要求元、矩形、再入を検査し、失敗時は元のサイズに戻す。ユーザー操作による変更はUI更新時に制約を適用する。 |
| [CLAPの遅延](../crates/clap-host/src/plugin.rs#L405) | [latency.get](https://github.com/free-audio/clap/blob/main/include/clap/ext/latency.h#L9-L20) の取得を有効化時と稼働中に限る。非稼働中の通知は次の有効化時に反映する。子の記述を更新できないときは、[親の遅延反映](../crates/audio-graph-plugin/tests/audio_path.rs#L47)も復帰まで待つ。 |
| [CLAPの画面終了](../crates/clap-host/src/host.rs#L577) | 破棄済みなら `hide` は呼ばず、[規格の確認応答](https://github.com/free-audio/clap/blob/main/include/clap/ext/gui.h#L215-L221)として `destroy` を1回呼ぶ。画面の再生成時に古い終了・サイズ変更要求を取り除く。再生成後に旧画面から届く規格外の通知は、画面IDがないので区別できない。 |

## API移行の要点

| 呼び出し側 | 変更と理由 |
|---|---|
| [列挙と生成](../crates/plugin-host/src/scan.rs#L39) | `Module::open(path)` の戻り値から `classes()` と `create(id, context)` を呼ぶ。単発の `Plugin::load` も同じ経路を通る。[CLAPの初期化と終了の対](https://github.com/free-audio/clap/blob/main/include/clap/entry.h#L47-L68)を保ち、[再ロードで変わり得るVST3のクラス](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/base/ipluginbase.h#L61-L68)を同じファクトリから生成する。生成後はハンドルを解放できる。 |
| [プラグインの識別](../crates/plugin-host/src/scan.rs#L18) | `ClassInfo.identity` と `Binding.identity` は共通の `PluginIdentity { format, plugin_id }` を持つ。異なる形式でIDが同じでも[割り当てを引き継がない](../crates/subhost-adapter/src/slots.rs#L224)。`PluginRef` と `SubPluginRef` の代わりに `class()` を借用し、検索は `reference_candidates(&identity, path_hint, known)` に渡す。保存時のフィールド名は維持。 |
| [定期処理](../crates/plugin-host-api/src/traits.rs#L103) | 通常の更新には `tick_and_refresh()` を使う。コールバック配送だけなら `tick()`、停止後の記述の再取得だけなら `refresh_metadata()`。アダプタは全員のコールバックを先に処理し、[1件目の失敗で後続が止まるのを防ぐ](../crates/subhost-adapter/tests/contracts.rs#L242)。製品側は `Shared::tick_children()` にまとめた。 |
| [入力検証](../crates/plugin-host-api/src/buffers.rs#L304) | `BlockEvents` が時刻順と範囲を検査し、元のスライスを借用する。両形式の `process` はバッファ、入力数、空ブロックを同じ順で検査する。入力不正時には出力を消し、未送信の編集を保持する。音声処理側の呼び出し方は変わらない。 |
| [音声バス](../crates/plugin-host-api/src/params.rs#L303) | `io_layout()` は借用を返す。配列の添字はネイティブバス番号で、`is_aux` は[CLAPの指定](https://github.com/free-audio/clap/blob/main/include/clap/ext/audio-ports.h#L21-L26)と [VST3の種別](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstcomponent.h#L44-L53)から決まる。メイン指定のない先頭バスも、複数のメインバスも並び順を変えずに扱う。保存済みの接続と `AudioConfig` は従来の番号を使う。 |
| [ノート入力](../crates/plugin-host-api/src/params.rs#L314) | `note_dialects()` と `note_end_ports()` の代わりに `io_layout().note_inputs` を参照する。入力の有無は `accepts_notes()`。CLAPでは[ポートごとの対応形式と推奨形式](https://github.com/free-audio/clap/blob/main/include/clap/ext/note-ports.h#L16-L37)を公開し、[発音終了通知](https://github.com/free-audio/clap/blob/main/include/clap/events.h#L59-L71)とノートIDを保てる場合はネイティブ形式を使う。MIDIバイトだけを受ける入力は[MIDI 1.0に変換](../crates/clap-host/tests/fixture_plugin.rs#L385)する。MIDI 2.0やMPEのみを宣言する入力は列挙のみ。 |
| [VST3のエディタ](../crates/vst3-host-view/src/editor.rs#L38) | `PlugFrame` は内部化した。ホスト側の窓口は `EditorWindow::open` と `sync_size`。フレームが保持するハンドラ、ビュー、親ウィンドウの順に解放する。 |

MIDI 1.0では、キーとチャンネルの両方が具体的なノートを変換する。MIDI専用入力に対してどちらかを省いた離鍵や、MIDI専用入力を含む全ポートの離鍵が来た場合は、変換途中のイベントを一切送らず `ProcessStatus::Error` を返す。AudioGraphは[既存の処理失敗時の復旧](../crates/audio-graph-plugin/tests/reset.rs#L213)を使うので、同時に鳴っている別のノートも止まる。CLAP形式で扱える入力だけの場合はワイルドカードとノートIDを保つ。

### イベント入力の選択

[`activate_with_note_inputs`](../crates/plugin-host-api/src/traits.rs#L184) はネイティブ入力番号を受け取る。`Some(&[1])` では2番目の入力だけを使用し、`NoteEvent.port` も1のまま送る。`Some(&[])` でノート送信を無効にできる。`routable` は選択できる入力を示す。従来の `activate()` はVST3の先頭バス、CLAPの対応ポートすべてを使う。

[VST3の送信テスト](../crates/vst3-host/tests/contracts.rs#L268) はノートとCCを別々に観測する。[コントローラ割り当て](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivsteditcontroller.h#L542-L613)は有効な入力の宣言チャンネル数に応じ、1バス最大16チャンネル×130種類をメインスレッドで問い合わせる。変更通知時は次のブロック境界で表を交換できるようにする。全ポート向け離鍵を複数に展開して入力容量を超えた場合は、プラグインへ渡す前にブロック全体をエラーにする。

## 継続検討

- [エディタのスキャン](../crates/audio-graph-plugin/src/editor.rs#L219) は内部スレッドで継続する。既定の検索先で終了ログ後にCLIが残ったことが1回ある。検索先が空、同梱2本、初期化を3秒遅らせた同梱1本では再現せず、原因は未確定。DAWを起動したまま、画面終了・親DLL解放・検索終了の順序を切り分けたい。別プロセス化する場合も、同梱の実行ファイルがある場合だけ利用し、内部経路を残す。

## 製品とエンジンの保留案

- [Param → CC](../crates/audio-graph-engine/src/engine/notes.rs#L250) はノートを出力に渡しても、後段が読む押鍵状態を更新しない。`NoteIn → ParamToCc → NoteFollow(Gate)` に鍵盤の60と64を入力すると、変更前後ともゲートは0のまま。直結では1になる。比較用の環境で `Emit` にも [押鍵状態の更新](../crates/audio-graph-engine/src/engine/notes.rs#L425)を加えると、両鍵を離すまで1を保てた。修正する場合は全ノート操作の末尾に更新を集め、既存パッチでゲートやキー操作が新たに反応することを確認する。
- [MainState](../crates/audio-graph-plugin/src/shared.rs#L101)の公開フィールドを直接変更すると、音声への反映、画面の世代更新、保存のいずれかを飛ばせる。読み取り用の窓口と編集操作を分け、差し替え失敗時の復帰までを1操作に含める。直接操作しているテストと組み込み側に移行が必要になる。
- [NodeKind と分岐](../crates/audio-graph-engine/src/nodes/mod.rs#L342)、[保存用の登録](../crates/audio-graph-engine/src/nodes/persistence.rs#L194)、[追加メニュー](../crates/audio-graph-engine/src/nodes/mod.rs#L621)に同じ種類の一覧がある。まず登録漏れの検出を1か所に集める。宣言をまとめる場合は `NoteIn`、製品側で状態を持つ `Plugin`、UIなしビルドの扱いを先に決める。

## 規格対応後の検証

- ワークスペースのDebug、Release、全機能有効の各構成で722件、UIなしのエンジンで290件が通った。`cargo fmt`、全機能有効のClippyとRustdocの警告検査、ノード型の台帳照合も成功。Releaseビルドでは同梱の `nice-plug` に既存の[未使用変数の警告2件](../vendor/nice-plug/src/wrapper/state.rs#L182)がある。
- Windows x64で、CLAPとVST3の `editor` と `live` の起動・終了を、検索先を空にした設定で確認した。実DAW、Linux、macOSは未検証。
- 親と子の形式を組み合わせた4通りで状態の復元を確認した。ステレオ信号を使ったRelease版の直列接続では、両形式とも基準経路との最大サンプル差は0だった。
- 未接続のVST3バスに無音入力と破棄用出力を割り当てた。Debug版で `aux`、`delay`、`follow`、`outbus`、`tremolo` の警告は合計3,337件から0件になり、対照を含む9ケースで警告以外の出力は一致した。比較用コピーでの試行と、実装後のワークスペースで同じ結果を確認した。
- 音声処理中のメモリ確保を検査する `assert_process_allocs` を有効にしたDebug版でも、同じCLI試験で警告や異常終了はなかった。
- [変換できないMIDI離鍵](../crates/clap-host/tests/fixture_plugin.rs#L446)を含むブロックは、先に並んだパラメータ変更も送信しない。具体的なキーとチャンネルでの離鍵、ワイルドカードを使うCLAP入力、エラーからの復帰を別々に検証した。

## 初回点検と追加実験の条件

- CLAPでは [init失敗時のdestroy](https://github.com/free-audio/clap/blob/main/include/clap/plugin.h#L41-L51)、[flushとprocessの排他](https://github.com/free-audio/clap/blob/main/include/clap/ext/params.h#L276-L285)、[宣言ポート数](https://github.com/free-audio/clap/blob/main/include/clap/process.h#L41-L49)と [無効ポートのバッファ](https://github.com/free-audio/clap/blob/main/include/clap/ext/audio-ports-activation.h#L11-L18)を維持した。[VST3のパラメータキュー](https://github.com/steinbergmedia/vst3_pluginterfaces/blob/master/vst/ivstparameterchanges.h#L32-L49)は点間を直線で結ぶので、値を保持するCLAPと補間処理を分けた。
- Windows x64で同梱のテスト用プラグインを使い、両形式の状態復元、経路、ブロック長、エディタの起動と終了を検証した。実DAWと他OSの互換性は未確認。初回点検では15ライブラリのRustdocで公開宣言、メソッド、トレイト実装が比較元と一致した。公開APIの変更点は上記の移行表に記載した。
- 初回点検ではワークスペースのDebug、Release、全機能有効の各構成で697件、UIなしのエンジンで290件が通った。同梱CLAP・VST3を明示して、通常は外部プラグインがないと処理を省くテストも実行した。ノード型の台帳は29件で変更なし。ローカルのリリースタグから照合できた保存例は0件で、リポジトリの保存例はワークスペースのテストで確認した。
- 初回点検時のネイティブCLIは、比較元と同じ19ケースで終了コードと出力が一致した。実行時刻と比較用ディレクトリ名は除外した。VST3のバッファ警告も比較に含めた。
- 検索専用のテストモジュールの初期化を3秒遅らせ、1秒で画面を閉じると、CLAP・VST3ともに検索開始後、完了ログやキャッシュ保存を待たずにプロセスが正常終了した。VST3で5秒待った場合には検索終了と保存を確認できた。

## 初回点検時の計測

- [hybrid_audio_note](../crates/audio-graph-engine/examples/hybrid_audio_note.rs#L306) の62条件と [hybrid_keyparam](../crates/audio-graph-engine/examples/hybrid_keyparam.rs#L154) の90条件でチェックサムが一致した。前者ではイベント件数も一致した。Windows x64、Release、48 kHz、各21標本。比較元、変更後、変更後、比較元の順で実行した。
- `hybrid_keyparam` の5種類で命令数・レジスタ数は同じで、コンパイルと破棄の所要時間の中央値は約27〜37%短くなった。再生中の処理時間は条件による。例として `note_filter` の512フレーム・解像度1では、イベントが密なときは1ブロック30.9〜31.1 µsから26.7 µsに、無入力時は21.8〜22.1 µsから22.2〜22.3 µsになった。
- 一覧更新の比較では、各4クラスの模擬モジュール1,600件をすべてキャッシュに一致させた。WindowsのReleaseビルドで2回の準備後に7回ずつ測り、順番を入れ替えた2組の中央値は `c6c0fcc` の直前が312・316ms、直後が248・258ms。検索、ファイルの読み書きを含み、実プラグインのロード時間は含まない。64、512、1,600件のすべてでキャッシュの内容がバイト単位で一致した。
