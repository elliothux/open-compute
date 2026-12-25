---
title: "当前 release 恢复"
---

触发信号：当前二进制损坏、主机恢复，或 schema/运行时身份校验失败。影响面是平台数据目录、当前 executable/runtime pin 和快照中的全部状态。本流程对应**同版本快照恢复**，与跨兼容版本的 receipt 管理 [`ocd upgrade`](/zh/docs/operate/#备份升级与恢复) 属于不同路径（计划中的同机保数据迁移见 [R5](https://github.com/elliothux/open-compute/blob/main/docs/r5-upgrade-reliability.md) / [#159](https://github.com/elliothux/open-compute/issues/159)）。

只读诊断：核对二进制 capability 的完整 release 身份及当前配置；未登记实例或存在多个实例时显式传入 `--config`，且不修改已有数据库：

```sh
/opt/open-compute/ocd --config /var/lib/open-compute/instances/default/compute.toml capabilities --json
/opt/open-compute/ocd --config /var/lib/open-compute/instances/default/compute.toml doctor --json
```

允许的 mutation：经 operator 确认后停止 service，使用同一 release 的已验证二进制，按[全新主机恢复](/zh/docs/ocd/incidents/fresh-host/)将经过认证的快照恢复到明确指定的新目录。恢复前必须满足 source release、配置策略、master key、同一种 object backend、同一 authority fingerprint 和完整 schema 身份校验。不得直接覆盖、降级、自行修复或清空现有目录。发行构建、下载 runtime 和替换二进制仍需单独批准。

预期是当前 schema 被严格验证，恢复只发布完整的新目录并写入 `last-restore.json`。未知或不匹配 schema、checksum、release/pin、配置策略、快照签名或 key 是停止条件；不存在通过升级命令绕过检查的路径。

回滚当前数据状态同样使用同一 release 的已验证快照和全新目录，并接受该快照的明确 RPO；恢复不会撤销快照之后的外部副作用。Worker 的部署 promote/rollback 是另一个仍然支持的产品操作，不等同于平台版本升级。

验证包括只读 doctor、当前产品 smoke、重启写读及 snapshot inspect；没有实际执行的验证不得记为成功。
