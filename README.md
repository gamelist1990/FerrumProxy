<div align="center">

# FerrumProxy

**Minecraft（Java / Bedrock・NetherNet）と Web のための超低遅延 Rust リバースプロキシ**

![Rust](https://img.shields.io/badge/Rust-stable-orange?logo=rust)
![Runtime](https://img.shields.io/badge/runtime-Tokio-blueviolet?logo=rust)
![License](https://img.shields.io/badge/license-MIT-green.svg)
![Binary](https://img.shields.io/badge/binary-~8.8MB-brightgreen)
![RAM](https://img.shields.io/badge/RSS-~10MB-brightgreen)

</div>

FerrumProxy は、Minecraft サーバー（Java Edition / Bedrock Edition・Geyser / NetherNet）および Web サービス（HTTPS / HTTP/3）を安全かつ極限まで低い遅延で中継する、単一バイナリの Rust 製リバースプロキシです。

単なる転送だけでなく、**Linux `splice(2)` ゼロコピー中継・`SO_REUSEPORT` + `recvmmsg` マルチワーカー・Split-TCP BBR / `sch_fq` 優先制御・回線品質に応じた動的 TCP チューニング**により、光回線はもちろん、モバイル回線（4G/5G）・DSL/PPPoE・低速/高ロス回線でも低 ping と安定した体感を維持します。

---

## 目次

- [主な機能](#主な機能)
- [アーキテクチャと低遅延設計](#アーキテクチャと低遅延設計)
- [ベンチマーク](#ベンチマーク)
- [クイックスタート](#クイックスタート)
- [Linux 本番環境チューニング](#linux-本番環境チューニング)
- [関連ドキュメント・サブプロジェクト](#関連ドキュメントサブプロジェクト)
- [ライセンス](#ライセンス)

---

## 主な機能

### Minecraft（Java / Bedrock）特化
- **Java Edition（TCP）**: `PROXY Protocol v2` 付与、初回パケット結合送信、アクティブ時の事前接続プール（Warm TCP Pool）によるバックエンド 0-RTT 接続
- **Bedrock Edition（RakNet / NetherNet）**:
  - RakNet UDP セッション管理・`PROXY Protocol v2`（UDP）対応・サーバー一覧 Pong のポート/MOTD 自動書き換え・3 秒共有 Pong キャッシュ
  - NetherNet（WebRTC / HTTPS シグナリング + UDP）中継および SDP 候補書き換え（[設定ガイド](docs/nethernet-setup.md)）
  - Geyser 向け HTTPS 証明書連携（[FerrumGeyser](FerrumGeyser/README.md)）

### Web / リバースプロキシ
- **HTTPS / TLS 終端**: Rustls による OpenSSL 非依存の TLS 終端・証明書自動リロード
- **HTTP/3（QUIC）**: オプトインで有効化可能（[HTTP/3 ガイド](docs/http3.md)）
- **ホスト名・パスルーティング**: ホスト名ベースの振り分け、パス書き換え、`X-Forwarded-*` 保護

### セキュリティ・運用
- **O(log N) IP / VPN ブロックリスト**: 30,000 件超の VPN / データセンター CIDR フィードをソート＆結合レンジへコンパイルし、毎パケット約 14 回の比較で高速判定
- **DDoS Guard**: IP 単位のトークンバケットによる軽量レート制限（`Balanced` / `Strict` / `Off`）
- **管理機能**: Web 管理画面（[FerrumGUI](FerrumGUI/README.md)）、REST API、YAML ホットリロード、Discord Webhook 通知、プレイヤー IP 履歴保存、共有リレー（一時公開ポート）

---

## アーキテクチャと低遅延設計

```mermaid
graph LR
    Client["Client<br/>Java TCP / Bedrock UDP / Web"]
    subgraph Proxy["FerrumProxy (Rust / Tokio)"]
        Guard["IP Block O(log N)<br/>& DDoS Guard"]
        TCP["TCP Fast Path<br/>splice(2) Zero-Copy<br/>Adaptive TCP_INFO<br/>Warm TCP Pool"]
        UDP["UDP Multi-Worker<br/>SO_REUSEPORT + recvmmsg<br/>Shared Pong Cache"]
        HTTP["HTTPS / HTTP/3<br/>Rustls + Routing"]
    end
    Backend["Backend<br/>Velocity / Paper / Geyser / Web"]

    Client --> Guard
    Guard --> TCP --> Backend
    Guard --> UDP --> Backend
    Guard --> HTTP --> Backend
```

### 低遅延・高ラグ耐性（モバイル / DSL / 低速回線）の仕組み

| レイヤー | 実装内容 | 効果 |
|---|---|---|
| **TCP データパス** | Linux `splice(2)` ゼロコピー + `TcpStream::into_split()` ロックフリー中継 + `TCP_QUICKACK` 再セット | ユーザー空間コピー 0 回、40ms 遅延 ACK 回避、p99 ジッタ大幅削減 |
| **接続確立** | PROXY v2 + 初回ペイロードの 1 パケット結合 + Reactive `WarmTcpPool` | 接続時の余分なシステムコール・バックエンド 1 RTT 待ちを削減 |
| **UDP データパス** | Linux `SO_REUSEPORT` マルチワーカー + `recvmmsg(2)` 一括受信 + `OnceLock` プライマリターゲットキャッシュ | コア間ロック競合ゼロ、バースト時のパケットドロップ防止 |
| **回線別自動適応** | 2 秒毎の Linux `TCP_INFO` 監視による動的プロファイル切替（`Fast` / `MobileOrLossy` / `SlowOrDsl`） | モバイル・DSL・低速回線では `TCP_NOTSENT_LOWAT` を 4 KiB / 2 KiB、`TCP_MAXSEG` を 1360 / 1200 へ自動縮小しチャンク読み込み時の ping 爆上がりを防止 |
| **パケットロス回復** | `TCP_THIN_DUPACK=1` / `TCP_THIN_LINEAR_TIMEOUTS=1` / RACK-TLP / Early Retransmit / `tcp_mtu_probing=2` | 1 回の重複 ACK で即再送し、PPPoE や 4G/5G の MTU 差異・ロスによるフリーズを抑制 |
| **ゲーム通信優先 QoS** | ゲームソケットのみ `IPTOS_LOWDELAY (0x10)` を付与（Linux `sch_fq` の Band 0 に自動分類） | 同居する HTTP/443 大容量通信より Minecraft パケットをカーネル側で最優先送信 |
| **省メモリ設計** | 1 接続あたり初回 16 KiB（従来 3 MiB → 約 95% 削減）、LTO + シンボル削除済み ~8.8 MiB バイナリ | 1 GiB RAM クラスの低スペック VPS でもスワップせず安定稼働 |

---

## ベンチマーク

### Release ビルド実測（Linux x86_64 / 64B パケット × 3,000 回 / 30,000 CIDR 有効）

| パス | p50 | p95 | p99 | 備考 |
|---|---:|---:|---:|---|
| **TCP (`splice(2)` ゼロコピー)** | **88.6 µs** | **113.7 µs** | **132.4 µs** | プレーン TCP 往復 |
| **UDP (`SO_REUSEPORT` + `recvmmsg`)** | **76.6 µs** | **109.6 µs** | **127.9 µs** | 毎パケット 30k CIDR 判定込み |
| **常駐メモリ (VmRSS)** | **13.6 MiB** | — | — | 30,000 CIDR + 4 UDP ワーカー稼働時 |

手元環境での再現計測は `benches_udp/run_bench.py`（Python 3 標準ライブラリのみ）で実行できます。

```bash
cd benches_udp
python3 run_bench.py --count 1000 --size 512
python3 run_bench.py --count 1000 --haproxy
```

---

## クイックスタート

### 1. 入手またはソースからビルド

[Releases](https://github.com/gamelist1990/FerrumProxy/releases) からバイナリを取得するか、Rust（stable）でリリースビルドします。

```bash
cargo build --release
# 生成物: target/release/ferrum-proxy (~8.8 MiB)
```

### 2. 設定ファイル作成 (`config.yml`)

完全な設定例は [`config.example.yml`](config.example.yml) を参照してください。

```yaml
endpoint: 6000
debug: false

listeners:
  # Minecraft Java + Bedrock (NetherNet) の例
  - bind: 0.0.0.0
    tcp: 25565
    haproxy: true
    target:
      host: 100.127.205.69
      tcp: 5000

  - bind: 0.0.0.0
    tcp: 19132
    udp: 19132
    haproxy: true
    bedrockTransport: nethernet
    target:
      host: 100.127.205.69
      tcp: 19132
      udp: 19132

ddosGuard:
  enabled: true

ipBlock:
  enabled: true
  blockVpn: true
```

### 3. 起動

```bash
./ferrum-proxy --config config.yml
```

---

## Linux 本番環境チューニング

FerrumProxy は root 権限起動時に主要な Linux カーネルパラメータ（BBR / `fq` / `tcp_mtu_probing=2` / `tcp_notsent_lowat=16384` / `rmem_max=16MiB` 等）を自動適用します。

さらに外向き NIC（例: `ens3`）の qdisc を `sch_fq` に設定すると、BBR の per-flow ペーシングと `IPTOS_LOWDELAY` ゲーム優先キュー（Band 0）がフルに効きます。

```bash
# 例: 外向き NIC (ens3) に低遅延 sch_fq を適用
sudo tc qdisc replace dev ens3 root fq \
  flow_limit 100 quantum 1514 initial_quantum 3028 ce_threshold 2ms
```

---

## 関連ドキュメント・サブプロジェクト

- **設定サンプル**: [`config.example.yml`](config.example.yml)
- **NetherNet セットアップ**: [`docs/nethernet-setup.md`](docs/nethernet-setup.md)
- **HTTP/3 設定・検証**: [`docs/http3.md`](docs/http3.md)
- **Web 管理画面**: [`FerrumGUI/README.md`](FerrumGUI/README.md)
- **Geyser 証明書連携**: [`FerrumGeyser/README.md`](FerrumGeyser/README.md)

---

## テスト

```bash
cargo test --release
```

---

## ライセンス

[MIT License](LICENSE) © gamelist1990
