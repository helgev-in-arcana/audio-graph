# v0.2.0 追加レビューと改善

対象は `68a8fe1..7c33026` の互換性対応。2026-11-01に Rust Programming Guide と Review Agent を用いてレビューした。

Review Agent の読み取り専用レビューを製品・engine・契約/CI/CLIの3担当に分け、担当範囲の差分と呼び出し元、テストを確認した。修正はレビューの後に別作業として行った。Rust Programming Guide は本番コードの責務・所有権・検証境界に適用し、テストコードには適用していない。

## 指摘と修正

| 優先度 | 問題 | 修正・確認 |
| --- | --- | --- |
| P1 | 画面の更新処理が `instances_by_node` と `plugin_names` を取り込まず、子GUI・学習ボタンと保存された名前を表示できない | `View::refresh_from` に更新を集約し、世代が変わったときはスナップショット全体を取り込む。初回表示と子の差し替えを回帰試験で確認 |
| P2 | 子stateの取り込み失敗時に、保存キャッシュから子を再作成し、保存以降のネイティブ編集を失う。移動済みモジュールの復旧にも古いパスを使う | 取り込み直前のnative stateと実際のロード先を取得して復旧に使う。退避に失敗した場合は取り込みを始めない。退避したstateは復旧失敗時も文書に保持する |
| P2 | 無関係な通常ノードの削除でも全native processorを停止・再起動する | 子を所有するノードの削除だけ停止する。存在しないノードの削除は変更なしとして扱う。保持中のノートと、編集中のcompile失敗時の再生継続を検証 |
| P2 | 異なるRowIdで同じnative入出力バスを指す保存データを受理し、一方の接続を無視する | `PluginPorts::validate` で入力・出力それぞれのバス番号の重複を拒否する。現在使用できない行も検査し、不正な文書は原文を保持して実行しない |
| P2 | CC入力の `channel` 欠落を、明示的な `null` と同じ全チャンネル受信として受理する | キーを必須とし、`null` は引き続き受理する。欠落と `null` を別ケースで検証 |
| P2 | パラメーター接続試験が音声用のrole 0を指定し、外部プラグインを指定したときだけ失敗する | パラメーター用のrole 1へ修正。同梱のnative fixtureを使い、環境変数なしでも接続から実際の出力ゲインまで検証する |

既存のUUID、文書版、node版、固定fixtureの内容は変更していない。受理済みの正しい文書の意味も変えていない。

## Rust Programming Guide に基づく改善

- スナップショットの更新判断を `View` に置いた。画面側がフィールドを個別に列挙して追随する必要をなくし、更新漏れを防ぐ。
- `Graph::validate(&self)` にグラフの整合性検証を集約した。`Document::edit_graph` が毎フレーム、検証のためだけにnodes/linksを複製する処理を除いた。編集失敗時に戻すためのスナップショットは維持する。
- state取り込み前の複製は、ネイティブ処理が一部変更してから失敗した場合にも戻せる、独立した復旧用データとして保持する。

## 検証

修正前のコードで、画面への対応情報の欠落、CC設定の欠落の受理、誤ったパラメーターポートへの接続、state取り込み失敗による編集喪失、退避失敗時の取り込み続行、存在しないノードの削除、nativeバス重複の受理を再現した。

修正後の差分も別担当が再レビューし、追加の指摘はなかった。

| 検査 | 結果 |
| --- | --- |
| workspaceテスト | 579件成功、失敗0。doctestを含む |
| UIなしengineテスト | 257件成功、失敗0。doctestを含む |
| clippy（workspace・all-targets、警告をエラー扱い） | 成功 |
| fmt・差分の空白検査 | 成功 |
| workspace debug/release build | 成功 |
| release版のdaw_state_contract / exported_contract | 計5件成功 |
| VST3/CLAP bundle生成 | 成功 |
| UUID台帳・固定fixture、比較元7c33026 | active 29、retired 0、固定fixture33件を確認 |

増分cacheを無効にし、`CARGO_TARGET_DIR=target/v020-verify`、TMP/TEMPとAUDIO_GRAPH_CONFIGは `target/v020-test-temp` を使用した。ログは `target/v020-validation/review-*.log` にある。

`target/v020-verify/bundled/AudioGraph.clap` と `AudioGraph.vst3` を修正後のコードから再生成した。両bundleのバイナリはrelease契約試験がロードしたDLLとSHA-256が一致した。

`AE384C2F4200DC1BDBD5ECA894017460EC33A289B79743D9FB58099D8170799E`

実DAWでの操作とWindows以外の実行は今回の確認範囲に含まれない。state取り込み失敗後、子の再生成にも失敗する分岐はコード確認のみで、直接の故障注入試験は行っていない。環境変数で指定する既存の第三者プラグイン試験には、引き続き未指定時に処理を省略するものがある。
