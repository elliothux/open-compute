# I200–I201 批次：D1 应用迁移、Durable Objects 和外部代理

#200、#157、#199 和 #148 的实现与回归测试已合入主线。#201 已交付内存采样工具，长期内存增长仍单独跟踪。[主线修复提交](https://github.com/elliothux/open-compute/commit/7b4e634411997a332a1e567de717119fd45bf87b) · [#201 后续工作](../blocked/i201-workerd-memory.md)

## #200 D1 应用迁移

D1 现在支持给租户表和列改名、删除列，以及 Drizzle 的建表、复制、删除、改名流程。SQLite 编译改表语句时可访问所需的临时目录字段，这项授权在下一条语句开始时重置，平台元数据和迁移历史仍受保护。[D1 授权器](../../crates/storage/src/d1/hardening.rs)

公开 API 回归覆盖改表、失败批次回滚和重启后读回。Linux arm64 实测中，候选包接管 v0.4.0 写入的数据库，改名并重启后，原 UUID 和两行数据均保留。完整安装升级脚本已加入发布 CI，包含系统服务管理器的端到端流程仍待发布时验证。[公开 API 回归](../../crates/service/tests/p0_6_d1_gate/http_migrations.rs) · [安装升级脚本](../../test/install-lifecycle/run.py)

## #157 空闲 Durable Object

调度器只核对有未确认 alarm 变更或调度记录不一致的对象。V27 为旧对象登记一次可续跑的核对；新对象在首次变更 alarm 时登记。对象本地已提交的 alarm 即使丢失调度记录，也能在没有新业务请求时恢复并触发。[V27 迁移](../../crates/storage/refinery-migrations/control/V27__do_alarm_repair.sql) · [真实调度器回归](../../crates/service/tests/p0_8_scheduler_do_alarms_gate/p0_8_real_scheduler_alarm_matrix.rs)

Linux arm64 上，3 个从未设过 alarm 的对象空闲 100 秒，v0.4.0 额外构造了 6 次，候选包为 0 次。

## #199 Durable Object 磁盘阈值

创建新对象和报告健康状态都按进程可用字节判断：默认低于 10 GiB 时降级，低于 2 GiB 时停止创建新对象。回归覆盖两个阈值的边界、空间恢复，以及报告中的 926 GiB 磁盘剩余 36 GiB 场景；原先失败的 Python Durable Objects Gate 已通过。[阈值和旧配置升级步骤](../../apps/website/src/content/docs/zh/docs/ocd/configuration.md)

## #148 外部反向代理

原实现于 11 月 22 日合入主线，随后用该提交重建的二进制通过了 Caddy HTTPS 回源和 Firefox 验收。Dashboard 的 **Visit** 能打开带非默认端口的外部地址；解绑并刷新后，原地址返回 404，**Visit** 打开本地 Worker 并返回 200。[P24 实现记录](p24-external-proxy-worker-origins.md) · [浏览器回归提交](https://github.com/elliothux/open-compute/commit/07e01491e3ae8eb30a5be1691dd88c8a7319fc9c)
