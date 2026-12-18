# Hagency Agent 归属与消息处理

启动 `hagency-server` 时传入 `--json-logs`，可将每个日志事件输出为一行 JSON。默认输出文本，两种格式均按 `RUST_LOG` 过滤。

## 资源池 Agent 流程（schema 24）

新版 Desktop 通过 `resource-pool-agents-v1` 发现此流程。新 Agent 直接绑定资源池，不创建项目、项目容量分配或 Matrix Space。旧项目及其原始回执保留，供历史查询和清理使用；管理 API 不再接受新项目申请。

1. 资源 owner 在 Desktop 连接执行设备、建立资源配置并提交资源准入。资源获准接入后，owner 核对并发布容量授权，将可申请 Agent 的 Matrix 账号列入“Agent 申请者”。发布额度需要 owner 在原生确认窗口确认。
2. 申请者打开 **Hagency → 资源池**，可以分页查看不同 owner 提供的资源池。选择一个已向自己开放的资源池，填写 Agent 名称、说明、能力和额度，提交申请。
3. Desktop 使用申请者当前 Matrix 登录创建独立私聊并邀请 Hagency appservice，随后提交申请。私聊创建和申请分别保存原始命令；网络结果不明确时使用“继续已保存的申请”恢复，不重复创建。
4. 所选资源 owner 在 **我的 Agent 与审批** 或 **待办** 中批准或拒绝。服务器管理员不能代替 owner 批准。批准后，原执行设备以原生账本确认余额并预留容量；批准本身不等于容量预留成功。
5. 服务器核验私聊成员和访问规则，创建并加入 Agent 身份；设备核验运行时。申请者可在 Agent 详情查看进度、调整自动回复开关，并在同名私聊中向 Agent 发消息。
6. 申请者可移除自己的 Agent；资源 owner 可停止供给。停止会阻止新任务并启动清理，已消耗及尚未明确的用量继续保留，不能从界面推定已退款。

每个 Agent 使用一个选定的资源池。资源池列表展示已发布额度；实时可用余额由执行设备确认，不能把发布额度当作当前剩余量。新的容量授权不再有“批准自己管理的项目”选项。

验证至少覆盖两位资源 owner、一个普通申请者和一个管理员：跨 owner 可见性、只有选定 owner 能审批、请求重试不重复、余额不足拒绝、私聊执行及下一次任务、申请者移除与 owner 停供、断线恢复和旧数据升级。不要为测试发布真实资源额度；使用单独测试设备、账号和账本。


[English](OPERATIONS.md) · [文档目录](README.zh-CN.md)

当前实现采用必装的集成 Appservice、永久个人 owner 与本地执行。
Fleet/Hafleet、Engagement、资源 allocation 审批、旧 native enrollment、
authority import 和旧 Miniapp aliases 已从生产代码删除。不兼容、不导入旧业务结构。
具体切除审计见 [实施边界](../crates/agent-service/legacy-cutover.md)。

## 组件边界

| 组件 | 职责 |
| --- | --- |
| Palpo | 原有 Matrix 用户、Room、Space、事件、客户端/联邦协议、Appservice 与通用管理 API |
| Pasion | 个人账号、OAuth/OIDC、授权 scope、会话、注册与管理员角色 |
| `crates/agent-service` | 新 PostgreSQL 身份/设备、永久 owner、Project/Room 创建权、租约、owner 事件队列与回复 outbox |
| `crates/backend` | 同一进程/listener，必装 Appservice 注册、可信 Matrix gateway/worker、受限网页认证/BFF |
| `crates/frontend` | Palpo/Pasion 通用管理与 Project/Agent 身份、绑定、创建策略界面 |
| `chrislearn/hagency-client` | Codex 执行、每 Room/user 配额、请求用户过滤、风险工具决策和实际用量记录 |

Palpo/Pasion 的原有功能与数据库 schema/migrations 不由 Hagency 新域修改。
三个独立数据库继续使用：Hagency 新 schema 为 `hagency_agent_v1`，Palpo/Pasion
各自管理自己的 schema。旧 `hagency_admin_state` document 不再加载或迁移。

## 身份与创建权限

管理 schema 22 起，项目经理与项目管理员永久合并为一个**项目经理**角色。
项目获批时自动将项目权限赋予该项目经理。由同一人设置并验证 Matrix 工作区、
申请 Agent、确认 Agent 准入与预算追加，以及移除 Agent。确认操作仍然保留，
无需另一个项目管理员账号或指定步骤。资源所有者同时负责容量协调；服务器全局管理员继续负责准入审批。

升级时，原有独立项目权限合并到项目经理，同时保留旧权限记录及不可变的命令、
审批历史。权限发生变化的项目需由经理更新设置条件，并在原始 Matrix 房间中
重新验证成员权限；依赖旧权限的执行会被停止授权，未解决的容量占用仍需等待
清理完成。旧 API 中名为 `administrator` 的字段表示项目经理，指定其他人会被
拒绝。会话能力声明包含 `project-manager-authority-v1`。

管理 schema 23 起，资源所有者自动成为容量协调者，资源登记和原生容量核对
不再提供独立协调员选择。资源所有者批准项目容量预留，项目经理批准预留内的
Agent。若所有者同时是项目经理，仍需遵守容量授权中明确的自行审批设置。

升级保留原始容量凭据、已接受的执行命令与用量历史，把当前资源权限及分配
审批人设为资源所有者，并保存不可变的迁移审计记录。待办通知转交所有者。
所有者可继续使用历史委托凭据，不修改原始摘要或重置容量。会话能力包含
`resource-owner-coordinator-v1`；无需单独的协调员账号。旧通信字段名称继续
保留，以支持已保存命令的恢复。

启用项目容量预留时，会话在第一笔授权产生之前就声明
`admission-bound-grants-v2`。Desktop 据此核对并发布 version 2 原生容量凭据，
绑定资源当前已批准的 `admissionRequestId`；发布者必须是已登记的所有者执行设备。
审批或执行设备不匹配时拒绝发布。同一准入审批的授权撤销后不能另发一笔授权，
原命令重试则恢复已有结果。version 1 历史凭据保持原始序列化和摘要。
第一笔有效授权发布后，服务器会为符合条件的已获批项目生成容量审批，进入资源所有者待办。

用户使用自己的 Matrix 账号通过 Pasion Authorization Code + PKCE 登录。
服务器经 Pasion introspection 和真实 Matrix whoami 核对 issuer/subject/client/MXID
后才建立短期用户授权；每个本地安装的设备凭据受用户 session、generation、撤销与
真实时钟约束。客户端不能提交“我是某个 owner”的 JSON 来取得权限。

Agent 创建后 owner 与 puppet MXID 永久固定，无转让接口或修改/删除归属路径。
Agent 不属于单一 Project，同一 Agent 可以有多个 Project/Room bindings。
每个 binding 独立检查权限、生命周期、generation 和 Room 范围；跨 Project
不能借用另一处创建许可或投递授权。本地上下文/预算也应按 binding 隔离。

Project 一对一登记 Matrix Space。Room 保留独立成员关系，加入 Space 不等于
自动加入所有子 Room；创建要求 owner 当前同时加入 Space 与 Room，Room 实际
关联该 Space，且集成服务具备邀请能力。现有 Space/Room 由管理者登记为 Project/Room，
普通讨论组的创建和成员管理继续使用原有 Matrix 功能。

Project 创建默认允许成员，deny 优先于 default/allow。关闭默认许可可以设置
explicit allow；Matrix Space 管理者通过真实 power/state 权限更新政策，revision
防止并发覆盖。禁止创建不等于暂停已有 Agent；管理员暂停 Project/Room 与 owner
暂停 Agent/binding 是独立状态，owner 不能绕过管理员暂停。

## Appservice 与执行

集成 Appservice 是部署必装组件，不为每个用户或本地安装另建 Fleet/Appservice。
命名空间中的 puppet 必须有真实永久 owner 映射；未知保留名称不会凭查询自动创建
ownerless 身份。普通人员的 Matrix/Pasion 管理仍走原有权限接口。

AS transaction 先持久化再 ACK，客户端离线不阻止 ACK。可信 worker 根据 canonical
事件与新鲜 Matrix facts 路由，只有明文 mention 或已经登记的 thread 跟进触发。
Room/Space/owner/requester 的成员事实与 active Agent/binding/generation 在投递和
回复时重验；重放内容不同会冲突，队列有界。加密 Room 由执行端持有 Agent 的
Matrix 设备并在本地解密；服务器路由元数据，并检查成员与分配授权。等待能解密它的
执行端的资源池消息，为它所在 Room 的每个成员 Agent 保留，已停止的 Agent 也一样；
只有在 24 小时内、且其 Agent 仍按消息到达时那样运行时被接收，它才可能运行，否则它
像明文消息一样结束。它的元数据记录保留七天，以便 Room 的状态把它列为已结束，执行端
也仍可按这一结束接收它；只有 24 小时内的记录计入每个 Agent 10,000 条等待记录的上限。
资源池 Agent 始终使用执行端设备，因此资源提供者可以访问明文和 Agent
设备 token。撤销不能收回已经收到的密钥或明文。此功能需要兼容的执行端和对应的管理
功能开关；这些开关默认关闭。服务器测试不等于真实模型往返验收。

个人 Agent 默认使用执行端设备。如需保留服务器中转的个人 Agent 协议，可在 Hagency
配置中设置 `personal_encrypted_delivery = "ciphertext_inbox"`；这不会改变资源池
Agent 的路由。切换前应处理完已有个人加密任务，并让所有服务器实例使用同一模式；
每条个人 Agent 加密事件只会进入其中一条投递路径。

每 Agent 同时只有一个有效设备 execution lease。epoch/device generation/session
撤销令旧授权失效。ACK 只证明客户端持久化接收，start 与完成是另外的 durable 状态。
同 execution ID 的 start 重放不应重新运行模型。过期/接管后已开始任务转为 unknown，
不会自动交给新设备重复执行；已发生的本地 tool 副作用无法由服务器强制撤回。

回复先写 durable outbox，稳定 Matrix transaction ID 和固定 payload 支持精确重试。
未知网络结果保留原 txn，不构造新回复 attempt；authority 被拒绝后禁止自动重发，
已发送事实只能用实际 canonical event 与原 txn/payload 证明。后续跨 epoch 已知结果
对账必须是显式操作，不能放松原 submit_reply fencing，也不能释放未知模型费用/工具
副作用 holds。实施情况以新 transport API/测试为准，尚未实现的操作不能宣称可用。

显式已知结果恢复已由 `/hagency/api/v1/execution/replies/reconcile-known` 实现。
它保留原 `dispatchEpoch`，通过独立 `deliveryEpoch` 记录当前授权。已有 sent receipt
返回原 event ID；pending/unknown 仍使用原 txn/payload，blocked 不可解除。
见 [transport 合同](../crates/agent-service/src/transport-README.md)。

## 网页与原生 API

网页通过 Pasion 登录。通用 BrowserAuth 只提供 `/hagency/api/login/token`、`/hagency/api/session`、
`/hagency/api/logout`；session 每次重验身份/管理员资格，保留 cookie、CSRF、同源与 OAuth
handover 的安全处理，不初始化旧业务 store。

网页 `/hagency/api/browser/v1` 是封闭 BFF，只允许 Project、Agent、binding 的管理
操作。服务器从已保存的个人 OAuth grant 获取新服务授权，操作后注销，凭据不返回
网页；不开放设备执行或通用 HTTP 转发。创建 Agent 和更换执行设备需要设备凭据，
只能在 Hagency Desktop 中完成。原生 `/hagency/api/v1` 拒绝 browser
Cookie/Origin，负责 Pasion proof、设备和执行协议。AS 使用原有 Matrix AS 路由。

网页入口为 `/hagency/projects` 和 `/hagency/agents`。本地 token 配额、模型与工具
策略不在服务端界面审批。旧 Fleet/资源审批/账号审批页面及 aliases 均已删除。

## 验证

```sh
just check-agents
just check-agents-postgres
cargo test --locked -p hagency-server --lib browser_auth::tests
cargo clippy --locked -p hagency-server --all-targets -- -D warnings
cargo check --locked -p hagency-frontend --target wasm32-unknown-unknown
```

PostgreSQL runner 创建并删除专用随机测试库，不对现有业务库运行测试迁移。
真实部署与 PKCE/Matrix 投递测试见 `scripts/test-agent-integration.py`，运行参数以该
脚本说明为准。历史 Fleet 的验证记录仅是历史证据，不代表当前兼容或支持。


已验证登录的信任时长由 `authorization_window_ms` 配置，默认 30 秒，范围 30 秒至 2 分钟。会话最晚在最后一次证明后这么久结束，每个 Agent 执行租约都随会话结束，所以所有者电脑超过这个时长没有请求，就会失去它的 Agent，直到重新证明登录。只有在出示证明时带 `x-hagency-authorization-window-v2-ms` 请求头的客户端才会得到更长的窗口；客户端发送这个请求头，即表示它在各次调用间共用一个本地会话，更长的窗口对它没有代价。旧的请求头 `x-hagency-authorization-window-ms` 仍被接受，但无论请求多长都只给 30 秒；两个请求头同时出现时，以第二个为准；其他客户端也仍是 30 秒。因此，只发送旧请求头的电脑即使在配置了更长窗口的主机上也按 30 秒运行：Hagency Desktop 0.5.0-rc.19 是这样，本可以使用更长窗口、但还没有发送第二个请求头的构建也是这样。这样的电脑开始发送第二个请求头后，从它下一次出示证明起回到更长的窗口。正在处理消息的进程的活动租约只在客户端要求时才随窗口变化：它是 30 秒，所以这样的进程在 20 到 30 秒没有请求后失去租约，除非出示证明的同一请求还带 `x-hagency-activity-window: session`。带它的客户端接受与自己窗口一样长的活动租约，租约就与该请求获批的窗口一样长；没有第二个请求头时，这个窗口就是 30 秒。提供出去的东西（启动命令、票据、poll 分发、挑战）从不随窗口变化：固定为 30 秒，错过后会再次提供。代价是：在身份服务处被停用或撤销的登录，最长还能使用这么久；在本主机上的显式登出和设备撤销仍然立即生效。续期从不缩短会话：调小窗口后，每个会话保留已有的结束时间，之后再按新窗口计算，Agent 不会因此被收回。每次这样的续期都会记录日志 `session_renew_kept_end`，并给出保留的结束时间比证明晚多少（`kept_beyond_proof_ms`）。已经签发的活动租约也不会被截短：下一次续期的结束时间不早于它所续的那份租约。只有会话、设备或用户被撤销，或 Agent 所依据的预留结束时，才收回 Agent。以上自迁移 `2026-11-26-000155` 起成立：尚未执行该迁移的主机，在某台电脑的会话结束时间变小时会收回它的全部资源池 Agent，所以要先升级再调小窗口，并且在还有资源池 Agent 时不要执行该迁移的回退。Diesel 先回退最新的迁移，因此只有回退了它之后才轮到 `2026-11-26-000154` 的回退；要单独回退 `000154`，请手动执行它的 `down.sql`，并在同一事务中从 `public.__diesel_schema_migrations` 删除它那一行（`version='20261126000154'`）。它只恢复一条之后的迁移都不读的 CHECK 约束；带有该迁移的服务端下次启动时会重新执行它。只有在只凭第二个请求头授予更长窗口的服务端上，才把窗口调到 30 秒以上：更早的服务端凭旧请求头也会授予，于是也授予 Hagency Desktop 0.5.0-rc.19，而该版本每次调用都新建一个本地会话，随后会拒绝它自己的调用。出于同样的原因，只要还有电脑可能运行该版本，在把服务端退回到第二个请求头之前的版本前，先把窗口调回 30 秒。在丢掉日期的代理后面，server #126 之前的服务端不在应答正文里给出自己的时间（`observedAtMs`）：会话保留的结束时间比服务端现在授予的窗口更长时，每台在此期间续期的电脑（不只是重启或从睡眠中醒来的电脑），从那次续期后约 30 秒起就没有登录证明，直到某个应答带上服务端的时间，或者直到它在那个结束时间过去之后睡眠或重启；电脑一直运行，就一直没有：它自己的 Agent 因未获授权而停下，正在运行的资源池轮次失去租约并被永久收回，也不会开始新的工作。所以调小窗口后，先等一个旧窗口的时长，再把服务端退回到 #126 之前的版本；在这样的代理后面，只在它所服务的所有者都没有电脑托管 Agent 时，才调小这种服务端的窗口。顺序和回退方法见下面链接的文档。所有时限及其来源见 [Agent 执行的时限](design/hagency-time-limits.md)（英文）。

所有者电脑从服务器的应答读取服务器时间：登录、会话续期和身份检查（`GET /identity`）的应答正文带有毫秒级的 `observedAtMs`（服务端自 server #126 起给出，Hagency Desktop 自 Hagency Desktop #291 起读取），其他情况下读 `Date` 响应头。Hagency Desktop 只在应答恰好带一个 `Date`、带 `Cache-Control: no-store`（本服务器的每个 API 应答都带）、且没有非 0 的 `Age` 时才采用日期；身份检查的应答可能来自缓存，其正文中的时间也只在同样的条件下采用；登录和续期的应答不会来自缓存，其正文中的时间照收。因此服务器前面的代理或负载均衡必须原样转发 `Date` 和 `Cache-Control`，不得加上非 0 的 `Age`，也不得从缓存返回 API 应答。对于带 #291 的 Hagency Desktop 和带 #126 的服务端，剩下的唯一要求在 `GET /identity` 上：每次续期都以一次身份检查结束，并按两者中较早的结束时间计算，所以代理若在该应答上去掉 `no-store` 或加上 `Age`，每个证明都会被当作可能来自缓存，无论窗口多长，都只按默认的 30 秒对待，从发出请求时算起。没有服务器时间时，电脑分不清是窗口更长还是自己的时钟慢了：Hagency Desktop 把这样的证明和每一个回复授权都按默认的 30 秒对待，从它发出请求时算起；服务端给出的结束时间向后移动得比经过的时间少时，这个证明按前一个证明对待；一个也不拒绝。它仍在每次续期时请求更长的窗口（Hagency Desktop #291），所以服务端给出的结束时间会随服务端的时钟向后移动。Hagency Desktop #291 之前的构建在每个不带日期的应答之后只请求 30 秒，而服务器的会话仍可能保留它之前给出的更长的结束时间：从 Hagency Desktop #279 到 #291 之前的构建，电脑在睡眠或重启之后，可能一直没有证明，直到某个应答重新带上日期；带 #279 但没有 #284 的构建在每次登录或恢复之后，还会有大约一分钟没有证明。所以在丢掉日期（或有时丢掉日期）的代理后面，只要还有电脑运行这样的构建，就不要调大窗口：它们不读应答正文中的时间。Hagency Desktop 0.5.0-rc.19 则按自己的时钟最多只承认 31 秒的这类证明：窗口更长的会话的证明会被拒绝（`authorization_time_window_unavailable`），时钟慢了一秒以上的电脑连默认窗口的证明也会拒绝。

被收回（fenced）的 Agent 预留不会恢复，因此每次收回都在 `hagency_agent_v1.management_agent_fences` 留下一条记录，说明何时、为何：`fenced_at_ms`；`cause` 为 `dependency`（预留依赖的某一行发生了变化：会话或设备被撤销、授权关闭、资源池被撤回）或 `service`（服务自身的决定：启动超时、请求被取消、执行端不再持有该预留）；`facts` 是一个 JSON 对象，记下当时这些行的状态（`sessionRevoked`、`sessionEnded`、`deviceRevoked`、`deviceGenerationChanged`、`ownerActive`、`requestState`、`allocationState`、`grantState`、`poolGrantState`、`poolState`、`setupState`、`planState`、`projectActive`、`roomActive`、`startEnded`），其中不正常的那一项就是原因。此记录出现之前被收回的预留没有记录。

分配和授权的时间到期时，它们的状态不会改变，所以记录还写明收回时预留命令、分配、分配所属的授权和资源池授权各自已经结束多久（`reserveEndedMsAgo`、`allocationEndedMsAgo`、`grantEndedMsAgo`、`poolGrantEndedMsAgo`）。为负表示那个时间当时还没到，即原因不是它；资源池 Agent 后来的授权可以让它的预留延续到预留命令结束之后。服务自身做出的收回在 `source` 中写明是服务的哪一部分：

- `project_sweep`、`pool_sweep`：持有预留的电脑每次调用时都会运行的清理检查，发现它的请求、预留命令、分配、授权、项目配置或授权版本已改变或结束，或者它的设备或会话已改变（资源池 Agent 还包括它的资源池授权，或被拒绝的后继预留）。
- `runtime_sweep`：Agent 进程的启动超时（不按周期续期的预留）。
- `runtime_readiness`：进程的启动或预留已不再有效，且没有任何东西保留这个 Agent。`runtime_codex`：Agent 背后的贡献不再提供它所运行的运行时。
- `matrix_readiness`：Matrix 工作之前的检查发现预留已不再有效（例如时间已到），且没有任何东西保留这个 Agent。`matrix_membership`：它的 Matrix 成员资格已被作废。`matrix_identity`：Agent 本身或它的房间和空间已与预留不符。`matrix_observation`：它的房间已不能再作为项目或资源池的房间读取。`matrix_pool_invitation`：资源池房间对服务的邀请被拒绝。
- `executor_delivery`、`executor_result`、`executor_acknowledgement`、`assignment_read`：电脑收到命令、报告结果、得到确认或读取分配时，这个预留已经不再被保留。
- `request_cancelled`：管理者取消了请求。
- `ledger_replaced`：电脑的账本被替换。仍在等待该电脑上资源池 Agent 的消息随之结束（`assignment_authority_changed`，与之后才到达的消息相同），发送者立即就能看到它已结束。

数据库规则所做的收回没有 `source`，迁移 `2026-11-27-000158` 之前的服务器所做的收回也没有。该迁移的回退保留所有记录；回退期间新写的记录既没有 `source`，也没有这四个时间。

资源池 Agent 的进程被作废（fenced）时，同样在 `hagency_agent_v1.management_shared_runtime_fences` 留下一条记录：`fenced_at_ms`；`cause` 为 `dependency`（数据库规则所为：Agent 被停止，或它的预留被收回）或 `service`（服务所为：发现租约已过期，或超时兜底放弃了该进程）；以及 `facts`。预留的记录在 `source` 中写明是服务的哪一部分作废了它；与之对应，进程的记录在 `stopSource` 中写明是谁结束了该进程：`computer` 表示它的电脑报告了停止，`time_bound` 表示服务器的超时兜底放弃了它，`server` 表示服务或数据库规则的其他决定。紧挨着它，`released` 记下该进程有几条消息被放回队列，`releaseFailed` 记下有几条满足放回条件却未能放回（这三项从迁移 `2026-12-01-000169` 起才有）。其余的 `facts` 为 `stateBefore`、`stopped`、`leaseEndedMsAgo`（作废时活动租约已过期多久；为负表示租约当时还有时间，即原因不是租约）、`startWindowEndedMsAgo`、`controlMode`、`assignmentState`、`reservationFenced`，以及该进程已拿到但从未开始的消息数（`workNeverStarted`）和结果未知的消息数（`workUnknown`）。据此可以判断是哪个时限结束了一次运行。迁移 `2026-11-26-000156` 的回退只停止写入这两类新记录，已有记录保留。

进程在轮次开始之前就结束时，它拿到的消息只有在 `[management]` 下设置了 `enable_shared_demand_reoffers` 时才会被放回队列并再次提供（[Agent 执行的时限](design/hagency-time-limits.md) 规则 3）。该开关默认关闭，并且只在需求重试的各开关都打开时生效；它关闭时需求重试照常工作。只有在能读取电脑 `reoffers` 字段的版本已经上线之后才打开它。消息只有在其 Agent 能为它服务时才会被放回：判断规则与聊天状态决定是否向发送者提供“再次发送”的规则相同（预留仍然有效且未到期、执行端的账本未被替换、Agent 正在运行并且是该房间已验证的成员；`shared_agent_serves()` 加上服务对预留的检查，聊天状态在消息副本会到达的那个预留上读取它；放回时，服务在作废之前做这项检查，并把结果连同它的时钟通过 `hagency.shared_release` 交给数据库），并且只在该 Agent 没有已应用的预算时；停止（Stop）不会放回任何消息。发送者已记录为“已再次发送”给该 Agent 的消息（`management_shared_sent_again`）不会被放回，也不会重试，因为它的副本会代替它运行：在记录之前已被放回的消息，按没有请求重试的情形结束（`retry_not_requested`）。被放回的消息保留自己的 24 小时，从它到达时算起：它的重试进程只在这段时间内拿到它，时间一过就像对待任何从未开始的任务一样放弃它（`event_expired`，见下文 `queue.event_ttl_ms`）；这样放弃的任务不会再被放回。打开期间，发现接口列出 `shared-demand-retry-v2`，服务只按 ID 和原因记录日志：每条被放回的消息（`message given back to the queue at its process's fence`），以及每条未能放回的消息：一条警告 `message could not be given back to the queue; it ends as before`，带该消息的 `demand` 和 `work` ID、它的进程（`runtime`）以及 SQLSTATE（`kind` 为 `release_failed`；若查找这类消息本身失败，则为 `release_search_failed`，只带进程）。这样的消息随后照旧结束，其进程的作废记录在 `releaseFailed` 中计入它。无论开关是否打开，被放回的消息之后若被队列在未开始轮次的情况下结束，也会记一行（`message that was given back to the queue ended`，原因取自它的阻止记录：`retry_lapsed`、`retry_not_requested`、`retry_exhausted`、`reoffer_unsupported`、`retry_unsupported`、`time_bound_stopped`、`budget_applied` 或 `head_changed`）；被停止或过期的消息与任何等待中的消息一样结束，不记这一行。其预留被收回（迁移 `2026-11-29-000162`）或账本被替换时，它也这样结束。Agent 的预算队列在它等待执行端结束之前就记下它的结束时，这一行照样写出，与区块结束时相同，原因为 `budget_applied`。回退时：先关闭开关并重启服务；等到不再有消息在其进程结束后仍等待执行端（被放回过的消息、进程声明会收回消息却在拿到它之前就已结束的消息，以及尝试从未报告过进程的消息），即下面的查询返回 0。无论开关是否打开，每条都会在它唯一一次有界的等待结束时、几分钟内结束。较旧的程序会立即结束进程已报告过（被放回过的消息也在其中）且尚未打开重试的消息，不等执行端可能仍会请求的重试；早于迁移 `2026-11-28-000160` 的程序还会一直等待从未报告进程的启动的证据，直到消息自己的时限结束：

```sql
SELECT count(*) FROM hagency_agent_v1.management_shared_intake q
JOIN hagency_agent_v1.management_shared_demands d ON d.intake_id = q.id
JOIN LATERAL (
  SELECT runtime_id FROM (
    SELECT 0::bigint AS retry, runtime_id FROM hagency_agent_v1.management_shared_demand_starts WHERE demand_id = d.id
    UNION ALL
    SELECT retry, runtime_id FROM hagency_agent_v1.management_shared_demand_retry_starts WHERE demand_id = d.id
  ) x ORDER BY retry DESC LIMIT 1) s ON true
JOIN hagency_agent_v1.management_shared_runtimes r ON r.id = s.runtime_id
WHERE q.state = 'pending' AND r.state = 'stopped'
  AND NOT EXISTS (SELECT 1 FROM hagency_agent_v1.management_shared_demand_bindings b WHERE b.demand_id = d.id)
  AND NOT EXISTS (SELECT 1 FROM hagency_agent_v1.management_shared_demand_blocks k WHERE k.demand_id = d.id);
```

然后把程序退回到能读取 `reoffers` 的版本或更新的版本；要退得更早，必须先等所有带 `reoffers` 的需求启动结束，因为电脑会按原始字节重发已保存的启动，而更早的版本拒绝这个字段。这种拒绝（`invalid_management_payload`，HTTP 400）不记录任何东西，Hagency Desktop 也不因此结束任何消息：它每一轮都重发同一个启动，服务端则一直把那条消息作为该 Agent 最早的消息提供，所以在那条消息的 24 小时结束或 Agent 被停止之前，该 Agent 后面的消息都不会运行。`2026-12-01-000169` 的回退步骤只能在程序退回之后再运行（也可以不运行），因为本版本启动时会重新应用这个迁移。回退步骤移除放回消息的触发器，恢复它放宽的守卫和之前的作废记录，保留任务启动守卫对已放回任务的拒绝，并保留 `management_shared_demand_released_bindings` 及其守卫和函数。不运行它，较旧的程序也不会放回任何消息，因为只有本版本会设置触发器所需的会话设置（`hagency.shared_demand_reoffers`）。

之后要找出未能放回队列的消息（例如日志已经轮转之后），可以读取在 `releaseFailed` 中计入了它们的作废记录。每一行是已结束的进程仍持有、且从未开始的一条消息，只列出 ID：

```sql
SELECT f.runtime_id, f.fenced_at_ms, x.demand_id, x.work_id, q.event_id
FROM hagency_agent_v1.management_shared_runtime_fences f
JOIN hagency_agent_v1.management_shared_demand_bindings x ON x.runtime_id = f.runtime_id
JOIN hagency_agent_v1.management_shared_work w ON w.id = x.work_id
JOIN hagency_agent_v1.management_shared_demands d ON d.id = x.demand_id
JOIN hagency_agent_v1.management_shared_intake q ON q.id = d.intake_id
WHERE (f.facts::jsonb ->> 'releaseFailed')::bigint > 0
  AND w.started_at_ms IS NULL;
```

发送者的客户端把一条消息再发给它的某些 Agent 之后，会把这件事记入 `hagency_agent_v1.management_shared_sent_again`：每条消息、每个 Agent 一行（`room_id`、`event_id`、`agent_mxid`），记下发送者（`sender_mxid`）、最先指明的副本（`copy_event_id`）和 `recorded_at_ms`。此后，一旦该消息未经一轮运行就已结束，Room 的状态就不再向发送者提示把它再发给该 Agent。在消息会被放回的情形下（见上文），这样记录的消息也不会被放回或重试；除此之外，运行消息的任何部分都不读这张表。没有任何操作删除这些行，这是有意的：它们与明文消息的行（`management_shared_intake`）一样，没有期限地保留；一条仍在发送者最新 16 条之内的明文消息，如果它的这一行没了，就会再次被提示可以再发。每再发一条消息给一个 Agent，表中就多一行。迁移 `2026-11-30-000166` 的回退会删除这张表及其所有行；只有在服务端已经运行该迁移之前的版本时才执行它。

记录从不妨碍它所记的收回：写不进时，收回照常进行，只是没有记录。从迁移 `2026-11-28-000160` 起，数据库此时会在自己的日志里写一条警告，只写 ID 和错误的 SQLSTATE，不写别的：预留为 `agent_fence_record_failed intent=… request=… sqlstate=…`，进程为 `shared_runtime_fence_record_failed runtime=… assignment=… sqlstate=…`。服务看不到这些警告（它的数据库驱动不转交），请在 PostgreSQL 服务器日志中查找；按默认的 `log_min_messages`，警告会写入该日志。该迁移的回退恢复原来的做法：这类错误不再留下警告。从迁移 `2026-11-29-000162` 起，收回结束其预留下等待消息的那条规则也这样警告，并且从不妨碍收回：`fenced_assignment_waits_not_ended assignment=… request=… sqlstate=…`。它没能结束的消息在数据库里仍是等待状态，聊天状态照样把它们读作已被收回结束。预留的记录读不出其预留命令何时结束时，照常写入，只是没有 `reserveEndedMsAgo`，并留下 `agent_fence_reserve_end_unread intent=… request=… sqlstate=…`。`000162` 的回退恢复 `000160` 的做法：这类错误不再留下警告。迁移 `2026-12-01-000169` 重建进程的这条规则时保留同样的警告，它的回退恢复 `000160` 的规则。Diesel 先回退最新的迁移：要回退较早的迁移，须先回退比它新的迁移，`000169` 也在其中。`000169` 比 `2026-11-30-000164` 到 `2026-11-30-000167` 都新，与它们互不涉及对方的任何对象，所以从它退回只需运行它自己的回退步骤（有测试比较所得的结构）。运行过放回消息的早期草稿（编号 `2026-11-28-000161` 或 `2026-11-29-000163`）的数据库里记着这个版本，却没有对应的迁移。`000169` 会在草稿的改动之上再做一遍同样的改动，得到的结构相同；Diesel 回退到这个版本就会停下：`000169` 的回退步骤运行之后（它会撤销草稿所做的改动），手动删除草稿的那几行（`DELETE FROM public.__diesel_schema_migrations WHERE version IN ('20261128000161', '20261129000163');`），再继续回退。

离线未开始请求的期限由 `queue.event_ttl_ms` 配置，默认 24 小时，范围 1 秒至 30 天，按可信 AS 入站时间计时，路由重试不延长。发给资源池 Agent 的消息不受此项影响，固定等待 24 小时（见 [Agent 执行的时限](design/hagency-time-limits.md)（英文））。资源池 Agent 的进程已接受却始终没有开始的任务，同样只在这 24 小时内归该进程：此后该进程第一次可能开始它的步骤（任务轮询、该任务的开始请求，或活动租约的续期；活着的进程大约每十秒续期一次）放弃该任务（`cancelled`，时间记在 `hagency_agent_v1.management_shared_work_expiries`），消息显示为已过期（`event_expired`）；那次开始请求以及之后的开始请求都会被拒绝。对有周期的 Agent，周期一换，同样这些步骤也放弃这类任务，消息同样显示为已过期；记录的 `cause` 说明是哪一种（`day` 或 `period`，自迁移 `2026-11-30-000164` 起）。`000164` 的回退删除该列并保留全部记录；只有在服务端已换回此迁移之前的二进制后才能执行，因为本版本没有该列就无法记录它放弃的任务。更早的二进制也能在带有该迁移的数据库上运行，它在周期更换时放弃任务而不留记录，消息随后显示为从未开始。过期请求不能领取、ACK 或开始新的模型/工具动作；已开始任务的已知原结果仍须核验当前权限后结算及发送，unknown 与成本保留不自动释放。设备 poll 必须指定 `bindingId`，只领取明确启动的 Room。发现所有者成员资格或关联失效、傀儡被移除后，撤销受影响 binding 并递增 generation，进入 leaving 并在确认实际退群后 left；重新加入不自动恢复，需显式重新绑定/采纳，旧 dispatch 不复活。发送还核验傀儡当前 `m.room.message` power level；已观测撤权的旧回复不会在恢复权限后自动发送。

按周期续期的资源池 Agent 用服务端内置的时区数据库读取它的周期（`chrono-tz` crate，版本固定在 `crates/agent-service/Cargo.toml` 中）。日历所写的时区不在这个数据库里的 Agent，它的工作一步也走不了：它的进程的每次 work poll、每一步工作和每次租约续期都会被拒绝（`invalid_resource_grant_calendar`），所以正在进行的轮次随租约结束，工作记为 `unknown`，进程被永久收回；发给它的消息仍会被收下，一直等到各自的 24 小时结束。其他 Agent 不受影响，它所在房间的状态照常可读，demand poll 和每次读取它的预留是否仍然有效时都会记录一条警告，写明该 Agent 的 assignment。它的 fence、它的进程的清理以及这些进程停止的回执仍会照常下发和记录，所以它仍可被 fence 和清理，但服务端仍视为在运行的进程要等它停下、或该 Agent 被停止或被 fence 之后才会被清理：时限最迟在 attempt 最后一次证据之后 180 秒把它停下，但不管首个进程。executor 命令、runtime、attempt 和 Matrix 这几种 poll 会跳过它的任何会授予它权限的命令、进程或房间成员核验，并记录一条写明其对象的警告，照常为同一台电脑上的其他 Agent 服务；runtime poll 也不会为它签发首个进程。写有这种时区的新授予会被拒绝（`invalid_resource_grant_calendar`）。时区仍在数据库里、但其规则在授予的周期内变了（例如偏移量变了），以致授予读不出它存下的周期的 Agent，也是一样：它的各步都会被拒绝，demand poll 跳过它并记录一条写明其 assignment 的警告，它的周期按新规则读取。所以换用以另一个版本的该 crate 构建的服务端之前，先确认新版本认识已存日历中的每个时区，并查明它所带的时区数据库发布改了其中哪些时区的规则：`SELECT DISTINCT calendar::jsonb->>'timeZone' FROM hagency_agent_v1.management_agent_recurring_terms;` 列出这些时区，再与该版本所带的时区数据库发布中的时区对照。

Hagency Desktop #304 之前的版本（0.5.0-rc.19 及更早的所有版本）把每条以 `cancelled` 结束的消息都当作所有者的停止，并在那台电脑上停下该 Agent，涉及它的所有房间。资源池 Agent 与房间的绑定结束时（`room_authority_changed`：Agent 被移出该房间，或房间的权限失效），所有者电脑已领到但尚未开始的发给它的消息也以这种方式结束。这样的电脑随后不再为该 Agent 开始任何消息，尽管它的运行控制仍显示为运行中，直到所有者先按“停止”再按“运行”。把资源池 Agent 移出房间之前，先把运行资源池 Agent 的电脑升级到包含 #304 的 Hagency Desktop；已因此停下的 Agent 在“停止”再“运行”之后恢复运行。Hagency Desktop 0.5.0-rc.19 还从不归还它为预算队列中的消息保存的开始请求所占的位置：一旦该开始请求无法再进行（消息的周期已过、它与房间的绑定已结束、Agent 已停止），该 Agent 在预算队列中的后续每条消息都会在那台电脑上一直等到各自的 24 小时结束，即使“停止”再“运行”也一样，因为这个位置不随运行而变。之后的版本会在服务端读到该消息的结束时归还这个位置；在这样的电脑上，唯一的出路是升级。


## 成员资格丢失与重新绑定

所有者离开或 Space/Room 关系失效、Agent 被移除时，绑定递增 generation 并进入
leaving，实际 Matrix 退群确认后成为 left。后台也检查 suspended；查询失败保留待定，
不误判离开，被踢的 Agent 不自动重新 JOIN。恢复真实权限后需在确认 left 后显式
重新绑定/采纳，主人私聊可重新采纳原 Room。普通服务暂停仍可 resume，与成员资格
撤销不同；旧 dispatch 不复活，排队工作取消、已运行未知结果保留。详见
[实现记录](design/2026-10-10-agent-owner-room-membership.zh-CN.md)。

## 运行健康与正常停机

服务提供三个用途不同的探针：

- `/healthz` 是存活探针：进程正在提供 HTTP 服务。镜像 `HEALTHCHECK` 使用它，
  因此数据库、Pasion 或 Matrix 的暂时故障不会重启容器、连带中断 Matrix 同步和 OIDC。
- `/readyz` 是流量就绪探针。启动 AS 往返成功前返回 503；之后当 Hagency 数据库或
  内嵌 Pasion 数据库的 `SELECT 1` 失败（各自 2 秒超时）时返回 503。结果缓存 5 秒并由
  并发探测共享，探测频率不会放大数据库负载。响应体逐项给出 `ok` 或 `unavailable`。
  负载均衡应以它为准。
- `/workers-healthz` 用于告警：要求启动成功且队列持续运行；连续三轮失败、队列异常
  退出或 60 秒无活动时返回 503，恢复后重新健康。
  如启用内嵌 Pasion，响应还会给出 `pasionQueue`。worker 重启期间或超过 30 秒未完成一次轮询时，
  该字段为 `unavailable`，探针返回 503。
  上游故障（例如 Matrix 限流）可能让它
  暂时失败而进程本身无碍，所以应据此告警，而不是据此重启。空闲队列的成功检查也计作进展。这是队列运行健康，
不是对所有外部依赖持续发送主动探针。响应仅有队列名、固定错误码和时间，
不含用户、凭据或消息正文；错误日志按队列节流。
`membership` 队列的每一轮还会放弃超过宽限期仍无消息的资源池进程。某个进程放弃失败
不会挡住其他进程：它被记入日志（`Shared attempt time bound failed`，带运行 ID
和错误码），这一轮记为失败（`shared_attempt_timeouts_failed`），下一轮再试。
执行端的尝试轮询也会在自己的事务里先以同样方式放弃该电脑上无消息的进程：放弃失败的
那个进程以同一行日志记录、单独回滚，轮询继续进行。
同一轮还会结束在进程未开始轮次就结束后仍等待电脑的资源池消息（时限规则 3）：启动被放弃时进程
从未报告过的消息，以及启动时声明其电脑会收回消息的消息。两者都只等待一次、且有界：从进程被放弃起
180 秒（若电脑之后才首次请求重试，则从该请求起 180 秒）。届时仍在等待电脑的报告、或等待它所请求
的重试启动的消息就此结束：以"从未开始"（`never_started`）结束；若其启动声明电脑会收回
消息，则以等待结束（`retry_lapsed`）结束。若其 Agent 已应用预算，则两者都因该预算结束
（`budget_applied`），其队列把这一结束记为 `head_changed`，与旧协议已启动的每条消息相同。
无论哪种情况，只有在该 Agent 能接收新消息时，发送者才会被提示可以再发一次。已经结束的消息
（24 小时已过、被停止、其预留被收回、账本被替换、Agent 的预算队列已记下结束）保留那个结束。
某条消息结束失败时记入日志（`Shared message wait bound failed`，带需求 ID 和错误码），这一轮
同样记为失败。

SIGTERM 先停止领取新工作，内部 Matrix listener 继续处理已领取的上传/发送，
最多排空 35 秒并保存原回执，再优雅停止 HTTP 与 Pasion。Compose 停机宽限为
75 秒。超过期限的工作仍保留 unknown，禁止自动重试。升级块存储和看板 v7
前停止旧实例，不支持新旧 writer 混跑；大历史迁移应安排维护窗口。
发送 claim 在数据库与身份行锁等待后检查最后准入点。停机前已通过该点的事务
继续纳入排空，即使提交稍晚；仍在等待锁、尚未通过该点的工作不能取得新发送权。

文件投递活动上限为每主人 4096 件和 128 MiB，sent/cancelled 只保留永久见证；
unknown 继续占额度。看板删除附件保留原 ID、大小、SHA-256 和回执，并清除
payload、释放 20 件/40 MiB 活动额度。物理空间回收取决于 PostgreSQL VACUUM。

浏览器登录按直接 socket IP 限流，不信任任意转发头。同一反向代理后的用户
共享该代理的预算，除非在 `trusted_proxies` 中列出该代理（IP 地址或 CIDR 网段，
默认为空）。socket 对端在列表中时，预算归属于 `X-Forwarded-For` 中从右往左第一个
不在列表中的地址；其左侧的条目由客户端提交，一律忽略。只列出会把收到的对端地址
追加到 `X-Forwarded-For` 的代理，不要列出客户端可直接访问监听端口的网段。未发起
任何上游请求即被拒绝的请求（内容类型错误或缺少可用 bearer token）计入另一个更宽松
的预算，不会锁死正常登录。等待 Matrix 开通身份的新 OAuth 登录占用少量专用名额，
不占用共享登录并发池。Pasion 路由使用相同的已验证客户端地址。

依赖剩余风险及有时限的 CI 审计规则见 [依赖安全记录](DEPENDENCY_SECURITY.md)。

浏览器 BFF 的 GET 与写入均绑定原 CSRF；`/session` 仍用于 Cookie 会话恢复。
Hagency 退出撤销原会话与原 token，不调用缺少账号绑定的 Pasion Cookie SSO 退出。
Pasion 账户页的 SSO 会话可独立退出。注销后的无效 HttpOnly session ID 可能保留到
Cookie 到期或下次绑定覆盖，但服务器立即拒绝它；迟到注销响应不覆盖新账号 Cookie。
