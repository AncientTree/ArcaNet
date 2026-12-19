# Changelog

本项目遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 规范，版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [0.1.0-alpha] - 2026-12-19

首个公开测试版本，对应设计文档里程碑 **M1：多点在线与内网穿透**。

### Added

- `arcanet-p2p`：基于 libp2p 0.54 的 P2P 网络层
  - 持久化 Ed25519 节点身份（`identity.key`），重启后 `PeerId` 保持不变
  - 传输层支持 QUIC v1（UDP 4001）与 TCP + Noise + Yamux（TCP 4001）
  - Kademlia DHT（`/arcanet/kad/0.1.0`）、Identify（`/arcanet/id/0.1.0`）、Ping、AutoNAT
  - Circuit Relay v2 中继预约与中继连接
  - DCUtR 内网穿透打洞，自动将中继连接升级为 UDP 直连
  - 15 秒周期自动重试：中继断线重拨、预约丢失后重新申请、目标节点断开后经中继重连
- `arcanet-node`：统一二进制，支持 `--mode relay`（公网 VPS）与 `--mode peer`（家用 PC）
  - 命令行参数：`--mode`、`--port`、`--data-dir`、`--public-ip`、`--bootstrap`、`--dial-peer`
  - 支持 `--version` 查看版本
- 联调文档：`docs/M1-四节点联调调试文档.md`（四节点拓扑、预期日志、常见问题排查）
- 项目文档：`设计文档.md`（总体架构、协议规范与 M1–M4 里程碑）

### Known Issues

- 真实跨 NAT 打洞（DIRECT 地址为公网 NAT 映射地址）尚待按联调文档 5.1 节隔离虚拟网后复测
- M2 及以后的加密、纠删码、本地仓库、检索与 WebUI 尚未实现

[0.1.0-alpha]: https://github.com/AncientTree/ArcaNet/releases/tag/v0.1.0-alpha
