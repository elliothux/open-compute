# I201：workerd 请求后的内存增长

GitHub 议题 [#201](https://github.com/elliothux/open-compute/issues/201) 已于 2026-12-08 依据 v0.4.0 与 v0.4.1（含 workerd R27）在 Linux x86_64 上的 4 小时 10 分钟对照结果关闭；但 8–16 小时长期验收仍阻塞于原生 Linux x86_64 隔离主机，本记录据此保留在 `docs/blocked/`。[问题报告](https://github.com/elliothux/open-compute/issues/201) · [同批已实现事项](../implemented/i200-201-d1-migrations-workerd-memory.md)

## 已知结果

本地 arm64 短测中，v0.4.0 和 R26 候选包都复用了同一模块实例。连续 10 次请求后再发 4 次间隔一分钟的请求，workerd 私有脏页分别净变动 −1.67 MiB 和 +0.71 MiB。[快照缓存改动](https://github.com/elliothux/open-compute/pull/165) · [采样命令](../../test/stress/README.md)

报告者在 x86_64 混合负载下测得，每千次调用的匿名内存增量从 v0.4.0 的 219 MB 降到主线的 164 MB。他们自行构建的定时 GC 版本在轻载下运行了 18 小时，期间没有 OOM 或重启。[报告者的测量](https://github.com/elliothux/open-compute/issues/201#issuecomment-7242960268)

2026-12-08，在 Linux x86_64 同主机独立 1 GiB cgroup 限额下，v0.4.0 与 v0.4.1（已合入上游 [外部内存计量](https://github.com/cloudflare/workerd/pull/8496) 与 [空闲 GC](https://github.com/cloudflare/workerd/pull/8606) 的 R27）各自在约 4 小时 10 分钟的稀疏流量中处理了 251 次请求：v0.4.0 触及 1 GiB 上限并产生 swap，v0.4.1 的 workerd 私有脏页从 96 MiB 升至 101 MiB（峰值 103 MiB），均无重启。

## 待验证

取得原生 Linux x86_64 隔离主机后，用相同的 Worker、绑定和容器内存上限对比 v0.4.0 与当前 R27 正式包（或后续候选），覆盖空闲、连续请求和间隔请求，分别测量仍在使用的原生内存、私有脏页与 cgroup 匿名内存，以区分对象回收延迟与分配器保留内存的影响（参见[上游 Linux 分配器实验](https://github.com/cloudflare/workerd/issues/6894#issuecomment-5048907602)）。在 8–16 小时窗口内确认内存趋稳、进程持续服务并记录请求延迟；若仍持续增长，按相同负载继续定位保留内存来源。
