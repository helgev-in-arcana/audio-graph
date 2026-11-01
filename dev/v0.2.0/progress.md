# v0.2.0 実装の進捗

基準：68a8fe14c30a60e1cc5e64a5a4c040e5b1e1d29c。実装承認：2026-11-01。

設計は[plan.md](plan.md)、現状調査は[compatibility-audit.md](compatibility-audit.md)、議論途中の案は[design-notes.md](design-notes.md)。

| 段階 | 状態 | 検証・残作業 |
| --- | --- | --- |
| 資料整理 | 完了 | docsの調査・設計資料3件をdev/v0.2.0へ移動 |
| M0 保存callback | 作業中 | 実save、owner/非owner、再入、未適用incomingを検証 |
| M1 UUID・台帳 | 作業中 | node定数・codec metadata、追記検査を実装 |
| M2 文書所有 | 未完了 | Document、children、SubHost責務分離 |
| M3 安定端点 | 準備中 | PortKey/RowId、7種の行構造 |
| M4 版付き保存 | 未完了 | 文書版2、node版1、strict reader、Retained |
| M5 基準の固定 | 未完了 | fixture、DAW manifest、CI |
| M6 受入・版更新 | 未完了 | ビルド・bundle・実機確認範囲を記録 |

本番コメント・コミットは英語とする。作業中の生成物や検証ログはtarget以下に置き、成果物に混ぜない。
