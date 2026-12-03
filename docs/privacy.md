---
title: プライバシーポリシー
---

# プライバシーポリシー

最終更新日: 2026 年 12 月 3 日

Quaderno4Linux (以下「本アプリ」) は、富士通 QUADERNO などの電子ペーパー端末を Linux から管理するためのオープンソースのデスクトップアプリです。\
このポリシーでは、本アプリが扱う情報と、その扱い方を説明します。

## 概要

- 本アプリは、利用者の PC の上だけで動きます。開発者が運営するサーバーはありません。
- 本アプリは、利用者の情報を開発者や第三者に送りません。広告、アクセス解析、利用状況の収集も行いません。
- 本アプリが通信するのは、利用者の端末、Google (Google Drive との同期を使う場合のみ)、GitHub (新しいバージョンの確認) だけです。

## Google アカウントのデータの扱い

Google Drive との同期を有効にし、Google アカウントと連携した場合に限り、本アプリは Google API を通して次のように Google アカウントのデータを扱います。

### 求める権限

本アプリが求める権限は `https://www.googleapis.com/auth/drive.file` だけです。\
この権限で本アプリが扱えるのは、本アプリが Google Drive に作成したファイルとフォルダ、および利用者が Google Picker で選んで本アプリに渡したファイルだけです。\
Google Drive にあるそれ以外のファイルを、本アプリが見たり変更したりすることはできません。

### 扱うデータと目的

| データ | 目的 |
| --- | --- |
| 同期先フォルダ (既定は `/Quaderno`) の中のファイルとフォルダ (名前、内容、大きさ、更新日時、チェックサム) | 端末の文書と同期するため |
| Google Picker で選ばれたファイル | 同期先フォルダにコピーし、端末と同期するため |
| OAuth のトークン (アクセストークン、リフレッシュトークン) | 利用者の代わりに Google Drive API を呼び出すため |

本アプリが Google Drive に対して行う操作は次のとおりです。いずれも、利用者が同期や取り込みを指示したとき、または「端末に接続するたびに同期する」を有効にしたときにだけ行います。

- 同期先フォルダの作成と、その中のファイル・フォルダの一覧の取得
- 端末の文書のアップロードと、Google Drive のファイルのダウンロード
- 端末で名前を変えたり移動したりしたファイルとフォルダの、Google Drive での名前の変更と移動
- Google Picker で選ばれたファイルの、同期先フォルダへのコピー (元のファイルは変更しません)

本アプリが Google Drive のファイルやフォルダを削除することはありません。端末で削除したファイルも、Google Drive には残ります。

### 保存場所

Google から受け取ったデータは、利用者の PC と利用者の端末にだけ保存し、それ以外の場所には送りません。

| データ | 保存場所 |
| --- | --- |
| リフレッシュトークン | `~/.config/quaderno4linux/sync.json` (利用者本人だけが読めるパーミッションで保存) |
| アクセストークン | 本アプリのメモリ上だけ (終了すると消えます) |
| 前回の同期の状態 (ファイルのパス、チェックサム、端末の文書 ID、最終同期日時、同期しないことにした項目のパス) | `~/.local/state/quaderno4linux/sync/` |
| 転送中のファイル | 一時ディレクトリ。同期が終わると削除します |
| 同期したファイル | 利用者の端末 |

本アプリのログ (`~/.local/state/quaderno4linux/quaderno4linux.log`) には、同期できなかったファイルの名前などが記録されることがあります。ログも利用者の PC から外には送りません。

### Google API Services User Data Policy への準拠

本アプリによる、Google API から受け取った情報の利用と他のアプリへの転送は、限定的使用 (Limited Use) の要件を含め、[Google API サービスのユーザーデータに関するポリシー](https://developers.google.com/terms/api-services-user-data-policy)に従います。

> Quaderno4Linux's use and transfer to any other app of information received from Google APIs will adhere to the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements.

具体的には、本アプリは Google アカウントのデータを、上に書いた同期と取り込みの機能のためだけに使います。\
広告への利用、第三者への提供や販売、AI や機械学習のモデルの学習への利用は行いません。\
開発者を含め、人がデータを読むこともありません。

### 連携の解除とデータの削除

- 本アプリの「同期の設定」の「連携を解除」で、PC に保存したリフレッシュトークンを削除できます。
- Google 側で本アプリへのアクセスを取り消すには、[Google アカウントのサードパーティ製のアプリとサービス](https://myaccount.google.com/connections)から本アプリを削除してください。本アプリの「連携を解除」だけでは、Google 側の許可は取り消されません。
- PC に保存したデータは、`~/.config/quaderno4linux/sync.json` と `~/.local/state/quaderno4linux/` を削除すると消えます。
- 本アプリが Google Drive に作成したファイルは、利用者の Google Drive に残ります。不要であれば Google Drive から削除してください。

## そのほかの通信

- **端末との通信:** 文書の閲覧や転送、設定のために、USB、Wi-Fi、Bluetooth で利用者の端末と通信します。ペアリングで作った認証情報は `~/.config/quaderno4linux/` に保存します。
- **新しいバージョンの確認:** 起動時に GitHub の API (`api.github.com`) から本アプリの最新のリリースの情報を取得します。このとき GitHub には、通常の HTTPS 通信と同じく IP アドレスと本アプリのバージョンを含む User-Agent が伝わります。GitHub での扱いは [GitHub のプライバシーステートメント](https://docs.github.com/ja/site-policy/privacy-policies/github-general-privacy-statement)に従います。
- **MCP サーバー:** 利用者が `quaderno4linux mcp` を AI アシスタントなどの MCP クライアントに登録した場合に限り、本アプリはそのクライアントの求めに応じて端末の文書を操作し、文書とフォルダの名前、大きさ、ページ数、更新日時、端末の情報 (名前、バッテリー残量など) をクライアントに渡します。文書の内容は、クライアントが指定したローカルのディレクトリに保存するだけで、本アプリからクライアントには渡しません。クライアントに渡した情報の扱いは、そのクライアントの提供者のポリシーに従います。Google アカウントのデータは MCP クライアントに渡しません。ログは `~/.local/state/quaderno4linux/mcp.log` に記録します。

## このポリシーの変更

このポリシーを変更するときは、このページを更新し、上の最終更新日を改めます。変更の履歴は [GitHub のリポジトリ](https://github.com/YutoMaeda1209/quaderno4linux/commits/main/docs/privacy.md)で確認できます。

## お問い合わせ

このポリシーや本アプリでの情報の扱いについての質問は、[GitHub の Issues](https://github.com/YutoMaeda1209/quaderno4linux/issues) でお知らせください。
