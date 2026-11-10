# v0.2.0 実装・検証結果

基準：68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c。実装承認・検証：2026-11-01。
作業ブランチ：`codex/v0.2.0-compatibility`。

以下は `7c33026` 時点の初回検証の記録。最初のレビューは [review.md](review.md)、Argon・Sonnetの初回指摘への対応は [review-followup.md](review-followup.md)、再レビューでの修正・残った設計判断・最新の検証結果は [review-decisions.md](review-decisions.md) を参照。

設計は[plan.md](plan.md)、現状調査は[compatibility-audit.md](compatibility-audit.md)、議論途中の案は[design-notes.md](design-notes.md)。利用者向けの方針は[保存互換性](../../docs/compatibility.md)に記載した。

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
