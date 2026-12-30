# v0.2.0 実装・検証結果

## Beta初版の保存形式と復旧（`051b250` からの変更）

[作業計画](beta-work-plan.md)のP0〜P7を実装し、P8の保存例・仕様書とWindows x86_64での自動検証を終えた。**Cakewalk SonarでVST3のFX版とInstrument版の保存・再読込を確認した。** 操作手順は[ノード操作](../../docs/nodes-usage.md)、保証範囲は[保存互換性](../../docs/compatibility.md)にまとめた。

初版の文書は版2、ノード固有の設定は種類ごとに版1、単体ファイルの外枠は版1。保証の起点は最初に公開するBetaとする。`v0.1.*` と数値IDを使った開発途中の文書をUUIDへ変換する処理は用意していない。開けない文書は復旧待ちとして原文を保持する。

### レビューの順序

| 段階 | 実装と確認結果 | 主な確認先 |
| --- | --- | --- |
| P0・P1 | 診断の表示番号を広い整数で算出。ノードの編集と読み書きで行数・範囲を共有した。Mixは1〜8入力、ゲインは−100〜20 dB。Delayの最大時間は0.01〜2秒。Instrumentでも主入力の欠落でサイドチェインの番号がずれない | [境界例](../../compatibility/fixtures/boundaries/nodes-v1.json)、[ノード検証](../../crates/audio-graph-engine/tests/node_persistence.rs)、[音声経路](../../crates/audio-graph-plugin/tests/audio_path.rs) |
| P2 | ノード個体・配線の両端・スロット割当に個体UUIDを使用。読込時に短いIDへ変換し、処理中の参照を維持。CLIの独立した書き手も更新 | [文書例](../../compatibility/fixtures/projects/document-v2)、[保存処理](../../crates/audio-graph-plugin/src/state.rs)、[CLI](../../crates/host-cli/src/patch_state.rs) |
| P3 | Delayの表示番号とラインUUIDを分離。履歴の継承には同一文書内でラインとWriteの両方の一致を要求。複数のWriteを順に削除しても、別のReadに過去の信号が出ない | [履歴管理](../../crates/audio-graph-engine/src/engine/lines.rs)、[再コンパイル試験](../../crates/audio-graph-engine/tests/publishing.rs) |
| P4 | 別製品へ子を置換すると同じパラメーター番号への割当は保留。グラフと単体ノードの外部保存を実装。単体は `always_on` と行IDを保持する。グループ追加では内部配線と共有ラインをまとめて付け替え、単独Readは無音になる | [ファイル形式](../../crates/audio-graph-plugin/src/state/files.rs)、[追加処理](../../crates/audio-graph-plugin/src/document.rs)、[外部ファイル試験](../../crates/audio-graph-plugin/tests/external_files.rs) |
| P5・P6 | 文書全体と分離できた各レコードの原文を保持。値の修復、初期化、削除、重複配線の除去を選択し、影響を確認できる。候補を再度保存・読込し、受領世代が一致する場合だけまとめて採用 | [診断・修復候補](../../crates/audio-graph-plugin/src/state/recovery.rs)、[確定処理](../../crates/audio-graph-plugin/src/shared/recovery.rs)、[復旧試験](../../crates/audio-graph-plugin/tests/recovery.rs) |
| P7 | 通常の書き出しと復旧画面を追加。原文の退避を選択した場合は成功まで確定不可。エディターを閉じても原文が残り、同一内容をDAWが再送しても古い画面からの確定を拒否する | [画面と無画面テスト](../../crates/audio-graph-plugin/src/editor/files.rs)、[保存と受領の排他](../../crates/audio-graph-plugin/src/params.rs) |

正常なノード2個と範囲外のMixを含む作品で、確定前の再保存が2回とも元の文字列と一致し、選んだゲインだけを直して再読込できることを確認した。子のBase64だけが壊れた場合は、子の状態を破棄する選択で製品・配線・スロット割当が残る。接続先が曖昧な個体UUIDの重複や競合配線については部分修復を提示しない。復旧待ちの文書では通常の編集・演奏を止める。

グラフと単体ファイルの読込、単体・グループ追加、単体の復旧はRust APIで試験した。製品の画面で使える操作は書き出しと復旧。ファイルを開く操作、D&D、コピー＆ペーストのUIは後続の作業とする。

### 実装レビュー後の修正

3人の独立レビューの指摘9件と、判断が必要だった3件を反映した。初版の文書形式とノード版は維持した。

| 項目 | 修正後に確認したこと | 回帰試験 |
| --- | --- | --- |
| Delayの最大時間入力 | `0`、`.`、`5` を順に入力して確定すると、手動1.5秒は0.5秒に、0.25秒は0.25秒のまま。EnterとTabで確定し、Escで取り消せる。ドラッグは操作中から反映 | [キャンバス](../../crates/audio-graph-plugin/src/graph_ui.rs) |
| Writeの入力切断と履歴 | 音声128フレーム、サブブロック32、遅延64の例で、切断後にインパルスが出る位置は0のみ。パラメーターも履歴を読み切ったら0。同じWriteのA→B→Aは途中のプログラムを未採用でも履歴を捨て、同じ経路の再アクティベートでは保持 | [エンジン](../../crates/audio-graph-engine/src/engine/tests.rs) |
| 外部保存の代替データ | 子のゲインを1から2へ変更して外部保存し、次の取得が失敗した場合に、許可がなければファイルを作らず、許可があれば2を保存。警告のノード番号は選択欄と一致。DAWへの確定済み文字列は外部保存で変更しない | [書き出し画面](../../crates/audio-graph-plugin/src/editor/files.rs) |
| 子の置換失敗 | [候補の検証と採用](../../crates/audio-graph-plugin/src/shared/replacement.rs)を分離。保留線の復活による循環、起動拒否、編集中の既存の循環の3ケースで元の子と演奏を維持。起動拒否では割当・レイテンシー・再保存と再試行も確認 | [レイアウト](../../crates/audio-graph-plugin/tests/layout_validation.rs) |
| 子の直接配線とスロット | 未割当の旧行に続く配線を実行上の依存関係から外す。CLAP→VST3→元のCLAPで両方とも自動復帰。途中で手動変更した対象は新しい割当を優先 | [配線](../../crates/audio-graph-engine/tests/stable_ports.rs)、[製品の切り替え](../../crates/audio-graph-plugin/tests/document_fixtures.rs) |
| 原文保全と初期化 | 重複した `id` は部分復旧を拒否し、共通設定が重複しても特定できたレコードの原文は退避可能。JSONの予約キーを再解釈する前に拒否。初期化では未配線の行も含めて行ID・設定と増減を表示 | [復旧](../../crates/audio-graph-plugin/tests/recovery.rs) |

履歴の引き継ぎでは、新しい所有者にゼロ初期化済みの領域が渡るときの旧領域のクリアとコピーを省いた。この処理単体の時間は未計測。

### P8の自動検証

`CARGO_TARGET_DIR=target/beta-work`、`CARGO_INCREMENTAL=0` で検証。TMP・TEMP・AUDIO_GRAPH_CONFIGは `target/beta-tmp` 配下に設定した。テスト用の子と製品のバイナリを先にビルドした。

| 検査 | 結果 |
| --- | --- |
| fmt、Clippy（workspace、全ターゲット、警告をエラー扱い）、debug・releaseのworkspaceビルド | 成功 |
| `cargo test --workspace --locked --offline --no-fail-fast` | 671件成功、失敗0。doctestを含む |
| `cargo test -p audio-graph-engine --locked --offline` | UIを有効にしない構成で288件成功、失敗0 |
| release版のpluginライブラリと `audio_path`、`daw_state_contract`、`document_fixtures`、`exported_contract`、`external_files`、`graph_lifecycle`、`layout_validation`、`reactivation`、`recovery`、`state_reload` | 139件成功、失敗0。上のworkspace試験と重複する |
| `cargo xtask check-node-ids` | 29種類、廃止0。`v0.1.*` の8タグには保存例がなく、変更禁止の対象は0件 |
| `cargo xtask bundle audio-graph-plugin --release --locked --offline` | `target/beta-work/bundled` にCLAP・VST3を生成。各バイナリと試験したrelease DLLのSHA-256が一致 |

作業ツリーのJSONは36件。ノード29件、文書2件、境界2件、DAW・ポート・単体プリセット各1件。開発中の例を初版に合わせ、行数や時間の範囲を超えた値を異常入力として検査する。[履歴検査](../../xtask/src/node_ids.rs)では型UUID台帳を比較元コミットから追記専用とし、保存例はリリースタグに含まれた時点でパスと内容を固定する。初回Betaに向けた調整はmainへのマージ後も可能。

### 保存サイズと処理時間（実装レビュー前の測定）

`051b250` と変更後のreleaseビルドで、既定の入出力にパラメーターDelay 8組とConstant 49個を追加した同じ構成（67ノード・9配線、子なし）を比較した。時間は1回あたりのスレッドCPU時間。5,000回の平均を各9回取り、中央値と最小〜最大を示す。

| 項目 | `051b250` | 変更後 |
| --- | ---: | ---: |
| 文書のUTF-8サイズ | 11,056 B | 14,689 B（+32.9%） |
| `Document::decode` | 309 µs（206〜438） | 391 µs（256〜503） |
| `compile` | 53 µs（41〜91） | 63 µs（41〜116） |

この例では保存サイズが3,633バイト増えた。時間の分布は重なる。UUID化以外の検証処理の変更も含み、DAWの起動時間や演奏中のCPU負荷は測っていない。測定用コードとログはローカルの `target/beta-tmp/timing.rs` と `timing-cpu.log` に置いた。

### Cakewalk Sonarでの実機検証

Windows x86_64、Sonar 2026.10 Build 003。以下はVST3版の検証で、音の評価は含まない。保存結果はCWP内の `wrapper-state` を取り出して比較した。

#### FX版の変更通知と修復

96 kHzで Audio In → OTT（VST3）→ Audio Out を接続した。

- `aca7d2e` では明示保存後の再起動・再保存で内側の文書がバイト一致した。一方、OTTのDepthだけを65%から50%へ変更し、子と親の画面を閉じてCtrl+F4を押すと、保存確認が出ず変更が失われた。
- [変更通知](../../vendor/nice-plug/PATCHES.md)を追加した検証ビルドでは同じ操作で未保存表示と保存確認が出た。「はい」を選んで開き直し、OTTが50%であることを確認。内側の文書で変わったのはOTTのstateだけだった。
- その状態からAudio Delayを一組追加した場合も保存確認が出た。既存の配置を維持し、新しいWriteとReadの横間隔は256、両者のラインUUIDは一致した。
- 検証用コピーのDelayReadの最大時間を8.5秒に変更。復旧画面の退避ファイルはグラフ全体、ノード単体ともに原文と一致した。同名保存時はOSエラー80と別名を促す英語を表示。修復プレビューでは未保存表示が付かず、確定後に保存確認が出た。保存後の文書で変わったのは最大時間の8.5秒から2秒への変更だけだった。
- Sonarを再起動して修復済みCWPを開き、通常画面で最大2秒、手動0.25秒、OTTのDepth 65%を確認。通常の書き出しでグラフはCWP内の文書とJSONとして一致した。単体ノードは設定と `always_on` を保持し、配置と個体UUIDは含まない。書き出しでは未保存表示が付かず、続けてOTTだけを変更すると保存確認が出た。

変更通知を含むWindows x86_64の自動検証はworkspace 678件、UIなしのエンジン288件、release版の `host_dirty`、`exported_contract`、`daw_state_contract`、`recovery` の計25件が成功した。各実行の対象には重複がある。[ホスト通知試験](../../crates/audio-graph-plugin/tests/host_dirty.rs)はVST3とCLAPのコールバックを模擬ホストで受ける。

#### Instrument版の保存と子のGUI

`42e6cf5` でSub-blockを32から16に変更して保存した。開き直して再保存すると、内側の文書は初回とバイト単位で一致した。Sonarの再起動後も16を維持した。未配線のOTTを追加し、子のGUIでDepthを100%から65%に変えると未保存の印が付いた。終了時の確認で保存し、再読込後に65%を確認した。変わったのは子の `data.state` だけだった。

#### FX版の子の欠落と再発見

- `42e6cf5` でテスト用VST3が欠落したまま保存し、同じ場所にファイルを戻して **Plugin folders → Rescan** を実行した。欠落中と再発見直後の保存で内側の文書はバイト単位で一致し、Gain 0.375、スロット1のMode割当、配線2本が残った。
- 再発見後も画面上部に欠落警告が残ったため、`f2a8d9d` で警告をノードごとに管理するよう修正した。再試験では画面を開いたまま再スキャンすると、上部の警告とノード内の `not loaded` が同時に消え、Learn・GUIが再表示された。
- OTTの保存先パスだけを存在しないものに変えたコピーでは、製品IDから別の場所にあるOTTを自動で読み込み、Depth 65%を復元した。再保存しても `path_hint` を含む内側の文書はバイト単位で一致した。

#### FX版で未対応の保存形式を開いた場合

警告修正の再試験と同じVST3を使用した。Audio In → OTT → Audio Out と未配線のDelay一組を含むCWPを複製し、片方は文書の `version` を2から3へ、もう片方は5番のDelayReadの `data_version` を1から2へ変更した。元のCWPとの差は各1バイト。将来の形式を模擬するために版だけを変えた検証用データである。

両方とも通常編集・再生の停止を示す復旧画面になった。復旧を保留してCtrl+Sで保存したところ、CWP自体は更新され、内側の `wrapper-state` はそれぞれ入力の2,867バイトと完全に一致した。Sonarを終了して起動し直し、再保存した2件が同じ復旧画面に戻ることを確認した。

| 検証用の入力 | 復旧画面と **Save original** の結果 |
| --- | --- |
| 文書版3 | 文書全体が未対応と表示され、個別の修復は選べなかった。グラフ原文の退避ファイルは2,867バイトすべて一致した |
| DelayReadのデータ版2 | 5ノードのうちDelayReadだけが赤く表示され、設定の初期化か削除を選べた。ノード単体の退避ファイルは元レコードの263バイトすべてと一致した |

**Replace with new graph** で文書版3のグラフを置き換えると、文書版2でAudio InとAudio Outを直結した2ノード・1配線になり、子の状態やスロット割当は残らなかった。

DelayReadには **Reset settings** を適用した。データ版は2から1に、最大時間は0.5秒から2秒になり、ラインUUIDはプレビュー通り新しい値になった。元のDelayWriteとの共有が外れ、画面には `2 (no writer)` と表示された。プレビューにはUUIDの変更が表示されたが、未対応版では[共有関係を解釈しない](../../crates/audio-graph-plugin/src/state/recovery.rs)ため、接続が外れる相手の名前は出なかった。個体UUID、配置、手動時間0.25秒、ほかの4ノード、OTTの状態、配線2本、共通設定とスロットは元の作品と一致した。

どちらもプレビュー中はSonarの未保存マークが付かず、確定で付いた。ノード初期化直後にFX画面にフォーカスを置いたままCtrl+Sを押すと未保存マークが残り、CWPは更新されなかった。Sonarのトラック画面に戻して保存するとマークが消えた。再びSonarを終了・起動し、両方が通常の編集画面で開くことを確認した。再保存後も内側の文書は確定後の初回保存とバイト単位で一致した。

実機では復旧画面の停止表示・通常編集の制限と保存内容を確認した。復旧待ちの無音出力は[再読込の自動試験](../../crates/audio-graph-plugin/tests/state_reload.rs)で検査した。`state_reload` 9件と `recovery` 18件が成功した。

### 実機検証の範囲

Instrument版はFX版と[復旧処理を共有](../../crates/audio-graph-plugin/src/lib.rs)するため、同じ復旧試験は繰り返していない。子の欠落・再発見とファイル書き出しの実機確認はFX版のみ。CLAP版の実DAW試験は保留中。他OS・他DAWでの動作は今回の確認範囲に含めていない。

---

## 当初の計画とレビュー時点の記録

基準：68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c。実装承認・検証：2026-11-01。
作業ブランチ：`codex/v0.2.0-compatibility`。

以下は `7c33026` 時点の初回検証の記録。最初のレビューは [review.md](review.md)、Argon・Sonnetの初回指摘への対応は [review-followup.md](review-followup.md)、再レビューでの修正と検証結果は [review-decisions.md](review-decisions.md) を参照。

設計は[plan.md](plan.md)、現状調査は[compatibility-audit.md](compatibility-audit.md)、議論途中の案は[design-notes.md](design-notes.md)。利用者向けの方針は[保存互換性](../../docs/compatibility.md)に記載した。

2026-11-15時点の実装調査と、グラフ・ノード別の外部保存とユーザー選択による復旧の設計案は[recovery-design.md](recovery-design.md)を参照。

## 完了した作業

| 段階 | 状態 | 内容 |
| --- | --- | --- |
| 資料整理 | 完了 | docsの調査・設計資料3件をdev/v0.2.0へ移動 |
| M0 保存callback | 実装・検証完了 | 実CLAP/VST3 save、owner/非owner、同thread再入、別thread UI競合、未適用incomingとcapture中の再受領 |
| M1 UUID・台帳 | 実装・検証完了 | 29型UUID、追記専用register/retire、base比較、compiled registry照合、symlinkによる固定データ保護の迂回拒否 |
| M2 文書所有 | 実装・検証完了 | Document/children、NodeId Binding、復元済み子のbatch capture、stale結果拒否、失敗時resume |
| M3 安定端点 | 実装・検証完了 | PortKey/RowId、7種の行構造、ResolvedGraph、live/NoteStream同一性、native bus ordinal保持、ID枯渇時の追加拒否 |
| M4 版付き保存 | 実装・検証完了 | 文書版2/node版1、strict reader、重複key拒否、隣接移行runner、Retained、文書切替DSP reset |
| M5 基準の固定 | 実装・検証完了 | 29 node fixture、完全文書2件、DAW manifest1件、全29種類のport契約1件。合計33 fixtureを固定 |
| M6 版更新・build | 完了 | package0.2.0、debug/release build、VST3/CLAP bundle生成 |
| M6 実DAW・他OS受入 | 未実施 | この環境ではWindows x86_64の自動テストとnative fixtureによる確認まで |

## 自動検証

最終ソースを停止して、`CARGO_INCREMENTAL=0`、`CARGO_TARGET_DIR=target/v020-verify`で検証した。
TMP/TEMPとAUDIO_GRAPH_CONFIGはtarget/v020-test-tempへ向け、利用者の設定を変更していない。

| 検査 | 結果 |
| --- | --- |
| cargo fmt --all -- --check | 成功 |
| cargo clippy --workspace --all-targets --locked --offline -- -D warnings | 成功 |
| cargo build --workspace --locked --offline | 成功 |
| cargo test --workspace --locked --offline | 572件成功、失敗0（doctestを含む） |
| cargo test -p audio-graph-engine --locked --offline | UIなし構成256件成功、失敗0（doctestを含む） |
| cargo build --workspace --release --locked --offline | 成功 |
| release版のdaw_state_contract / exported_contract | 計5件成功 |
| cargo xtask bundle audio-graph-plugin --release --locked --offline | CLAP/VST3の両方を生成 |
| 台帳checker、比較元HEAD | active 29、retired 0、固定fixture33件を確認 |
| git diff --check | 成功 |

実プラグイン一覧の環境変数を使う既存の条件付きテストは、対象が未指定の場合に処理を省略する。上の件数を任意の第三者プラグインすべての動作保証として扱わない。

通常の増分cacheを使ったworkspaceテストでは、Rust 1.98.0のimport resolutionに関するinternal compiler errorが一度発生した。専用targetで増分cacheを無効にした最終検証は成功した。コンパイラの問題を回避するための製品コード変更は行っていない。

ログは `target/v020-validation/` のclean-build.log、clean-clippy.log、clean-tests.log、headless-tests.log、release-build.log、bundle.log、release-contract-tests.logにある。

## 生成物

- `target/v020-verify/bundled/AudioGraph.clap`
- `target/v020-verify/bundled/AudioGraph.vst3`

両bundle内のバイナリは、releaseのnative契約試験がロードしたaudio_graph_plugin.dllとSHA-256が一致した。

`C7F2FBD68EC4C3C67A244DA4E46A682AA996CD2178B4F67BBF945B1DFB1F91BD`

## 実装上の補足

- M0は4df3ab1、台帳・CIは57ace3d、文書・端点・版付き形式の一体変更はd9c9c0aへ分離した。資料整理はc87c48b。
- Graph・compile・UI・保存codecは同じ端点モデルを使う必要があるため、切替は一つの整合したコミットにまとめた。既存テスト・CLIの機械的な追随と固定JSONを含む。
- native busの幅0は番号を詰めず保持する。backendが表せない0幅aux越しの処理は診断付きで拒否し、保存リンクを残す。backend自体の機能拡張は行っていない。
- 未解決診断はcompile結果に属し、engine内にDocument revisionを重複させない。UI側の操作とlive表示は文書epochで区切る。
- CLAPのraw main/aux flagとaudio port IDは、ホストfacadeによる補完を避け、export契約試験で直接ABIを通して確認する。
- owner保存は保存開始時のDocument snapshotへnative結果を適用する。live文書への反映はepoch/revision/InstanceId一致時だけ行い、UIの後続編集を上書きしない。
- 同一文書のreactivateでは演奏状態を維持し、新しい文書epochではlatch・LFO・delay等をリセットする。

リリースタグ作成、remoteへのpush、公開は行っていない。実DAWと他OSの受入は公開前に別途行う。
