# I201：workerd 请求后的内存增长

#201 仍然开放。主线已复用部署快照，并提供 Linux 内存采样；项目自己的 8–16 小时对照需要一台可用的原生 Linux x86_64 隔离主机。[问题报告](https://github.com/elliothux/open-compute/issues/201) · [同批已实现事项](../implemented/i200-201-d1-migrations-workerd-memory.md)

## 已知结果

本地 arm64 短测中，v0.4.0 和 R26 候选包都复用了同一模块实例。连续 10 次请求后再发 4 次间隔一分钟的请求，workerd 私有脏页分别净变动 −1.67 MiB 和 +0.71 MiB。[快照缓存改动](https://github.com/elliothux/open-compute/pull/165) · [采样命令](../../test/stress/README.md)

报告者在 x86_64 混合负载下测得，每千次调用的匿名内存增量从 v0.4.0 的 219 MB 降到主线的 164 MB。他们自行构建的定时 GC 版本在轻载下运行了 18 小时，期间没有 OOM 或重启。[报告者的测量](https://github.com/elliothux/open-compute/issues/201#issuecomment-7242960268)

## 待验证

可先在 arm64 比较当前 R26 与包含上游外部内存计量、空闲 GC 改动的候选构建，并确认两个机制在测试配置中生效。分别测量仍在使用的原生内存和进程 RSS，以区分对象回收延迟与分配器保留内存的影响。[上游 Linux 分配器实验](https://github.com/cloudflare/workerd/issues/6894#issuecomment-5048907602) · [外部内存计量](https://github.com/cloudflare/workerd/pull/8496) · [空闲 GC](https://github.com/cloudflare/workerd/pull/8606)

取得原生 Linux x86_64 隔离主机后，用相同的 Worker、绑定和容器内存上限对照正式包与候选包，覆盖空闲、连续请求和间隔请求。按相同请求数核对模块实例标识、workerd PID、私有脏页和 cgroup 匿名内存，在 8–16 小时窗口内检查内存是否趋稳、进程是否持续服务，并记录请求延迟。若正式包未复现，记录环境差异；若候选包仍增长，按相同负载继续定位保留内存的来源。
