# Release notes

GitHub Releases 是发布状态和二进制的权威来源。本目录保存作为 GitHub Release 正文的版本说明；正文
不包含一级标题，页面唯一标题由 release workflow 设置。0.1.0–0.1.2 根据已发布 GitHub Release 内容回补，
后续版本应随 tag 提交。

正文只写三段：改了什么、怎么升级、是否有破坏性变更。不写面向谁、为什么值得用之类的价值陈述。

当前正式版本为 [0.4.1](0.4.1.md)（2026-12-06 发布，官方二进制覆盖 macOS ARM64、Linux x64 与 Linux ARM64，Linux 要求 glibc ≥ 2.34）。[#201](https://github.com/elliothux/open-compute/issues/201) 的关闭对照在同台 Linux x86_64 主机、1 GiB cgroup 限额、约 4 小时 10 分钟稀疏流量（251 次请求）下对比了 v0.4.0 与 v0.4.1：v0.4.0 触及限额并使用 swap，v0.4.1 的 workerd 私有脏页从 96 MiB 变至 101 MiB（峰值 103 MiB），无重启；该结论只覆盖已测时长，不声称完成了 8–16 小时压测。历史发行说明正文保持原样不改写。

| Version | Published  | Notes                      | GitHub                                                                    |
| ------- | ---------- | -------------------------- | ------------------------------------------------------------------------- |
| 0.4.1   | 2026-12-06 | [Release notes](0.4.1.md)  | [v0.4.1](https://github.com/elliothux/open-compute/releases/tag/v0.4.1)   |
| 0.4.0   | 2026-10-31 | [Release notes](0.4.0.md)  | [v0.4.0](https://github.com/elliothux/open-compute/releases/tag/v0.4.0)   |
| 0.3.0   | 2026-10-10 | [Release notes](0.3.0.md)  | [v0.3.0](https://github.com/elliothux/open-compute/releases/tag/v0.3.0)   |
| 0.2.4   | 2026-10-05 | [Release notes](0.2.4.md)  | [v0.2.4](https://github.com/elliothux/open-compute/releases/tag/v0.2.4)   |
| 0.2.3   | 2026-10-01 | [Release notes](0.2.3.md)  | [v0.2.3](https://github.com/elliothux/open-compute/releases/tag/v0.2.3)   |
| 0.2.2   | 2026-09-25 | [Release notes](0.2.2.md)  | [v0.2.2](https://github.com/elliothux/open-compute/releases/tag/v0.2.2)   |
| 0.2.1   | 2026-09-22 | [Release notes](0.2.1.md)  | [v0.2.1](https://github.com/elliothux/open-compute/releases/tag/v0.2.1)   |
| 0.2.0   | 2026-09-18 | [Release notes](0.2.0.md)  | [v0.2.0](https://github.com/elliothux/open-compute/releases/tag/v0.2.0)   |
| 0.1.10  | 2026-09-17 | [Release notes](0.1.10.md) | [v0.1.10](https://github.com/elliothux/open-compute/releases/tag/v0.1.10) |
| 0.1.9   | 2026-09-16 | [Release notes](0.1.9.md)  | [v0.1.9](https://github.com/elliothux/open-compute/releases/tag/v0.1.9)   |
| 0.1.8   | 2026-09-14 | [Release notes](0.1.8.md)  | [v0.1.8](https://github.com/elliothux/open-compute/releases/tag/v0.1.8)   |
| 0.1.7   | 2026-09-13 | [Release notes](0.1.7.md)  | [v0.1.7](https://github.com/elliothux/open-compute/releases/tag/v0.1.7)   |
| 0.1.6   | 2026-09-12 | [Release notes](0.1.6.md)  | [v0.1.6](https://github.com/elliothux/open-compute/releases/tag/v0.1.6)   |
| 0.1.5   | 2026-09-11 | [Release notes](0.1.5.md)  | [v0.1.5](https://github.com/elliothux/open-compute/releases/tag/v0.1.5)   |
| 0.1.4   | 2026-09-10 | [Release notes](0.1.4.md)  | [v0.1.4](https://github.com/elliothux/open-compute/releases/tag/v0.1.4)   |
| 0.1.3   | 2026-09-09 | [Release notes](0.1.3.md)  | [v0.1.3](https://github.com/elliothux/open-compute/releases/tag/v0.1.3)   |
| 0.1.2   | 2026-09-08 | [Release notes](0.1.2.md)  | [v0.1.2](https://github.com/elliothux/open-compute/releases/tag/v0.1.2)   |
| 0.1.1   | 2026-09-06 | [Release notes](0.1.1.md)  | [v0.1.1](https://github.com/elliothux/open-compute/releases/tag/v0.1.1)   |
| 0.1.0   | 2026-09-05 | [Release notes](0.1.0.md)  | [v0.1.0](https://github.com/elliothux/open-compute/releases/tag/v0.1.0)   |
