# evm2 入口：已知差异和共同 bug

本文列出 evm2 入口（`crates/leafage-evm-rpc/src/api_impl/evm2/`）和 revm 入口返回结果的差异，以及两个入口共有的 bug。范围是 evm2 的公共代码：引擎和 inspector、RPC 入口、配置转换、请求转交易。各链特有的差异随该链的迁移单独列出。

下面的差异都已接受，大多来自 evm2 1.0.0 和 evm2-inspectors，行为与当前的 geth、reth 一致。共同 bug 在 main 上也存在，各自单独提 PR 修复，不在迁移中修。

## 已接受的差异

### 执行和错误

| 差异 | 影响范围 |
|---|---|
| **余额补足。** 关闭余额检查、开启扣费时，evm2 先把调用方余额补到 `gas_limit * maxFeePerGas + value`，再按实际单价扣费；revm 只按实际单价扣，至少保留 `value`。只要 `maxFeePerGas` 高于实际单价，且余额低于 `gas_limit * maxFeePerGas + value` 就会触发，即使余额够付实际费用也一样。省略 `gas` 时默认取 RPC gas 上限（1 亿），很容易满足。 | 依赖 `msg.sender.balance` 的合约可能在 revm 回滚、在 evm2 成功；`simulateTransactions` 会把余额差带到同一批的后续交易。没有费价的请求、付得起最高费用的调用方，两边余额相同。 |
| **没有 `to` 的 blob 或 7702 请求。** 带 blob 字段或 `authorizationList`、没有 `to` 的请求返回 -32602（`blob transaction is a create transaction` / `EIP-7702 authorization list has invalid fields`，文字同 reth）；revm 43 按合约创建执行。这两种交易都不能创建合约。 | 所有执行接口。批量接口（contractMultiCall、simulateTransactions、pre_traceMany、eth_multiCall）里只要有一项命中，整批只返回这个错误，和其他请求参数错误的处理相同。 |
| **无效交易的错误文字。** 交易校验失败时错误码与 revm 相同，文字用 evm2 `HandlerError` 的（如 `invalid chain id: expected 1, got 2`，revm 为 `invalid chain ID`）；estimateGas 的 `Invalid transaction: ..` 也打印 evm2 的变体（如 `InvalidChainId { expected: 1, got: 2 }`）。`Insufficient funds`、`Invalid nonce`、`Invalid gas limit`、`Caller gas limit more than block` 这几个固定文字不变。 | 只差错误文字，错误码相同。 |
| **校验顺序。** 多项校验同时失败时，先报的错误可能不同。例：空授权列表加错误的 chain id，evm2 报空列表，revm 报 chain id。 | 只差错误。 |
| **预编译错误原因。** 预编译以非 OOG 原因失败时，evm2 报 `PrecompileError`，revm 报 `PrecompileErrorWithContext("<原因>")`。 | 只差错误文字，错误码相同。reth 与 evm2 相同。 |
| **modexp 输入长度极大。** evm2 先扣 gas 再查 EIP-7823 的长度上限，报 -39001 `OutOfGas(Precompile)`；revm 报 -39004 `PrecompileErrorWithContext("Modexp limit all input sizes.")`。 | 两边都耗尽全部 gas。geth、reth 的检查顺序与 evm2 相同。 |
| **余额溢出。** 转账使收款方余额溢出时，evm2 截到最大值，revm halt `OverflowPayment`。SELFDESTRUCT 转出余额时 revm 不报错，结果回绕成很小的值。 | 只有余额接近 `U256::MAX` 时能触发：state override 覆盖余额，或在 Arc 的模拟里以代币合约身份铸出这么多。 |
| **创建者 nonce 为 `u64::MAX` 的嵌套创建。** evm2 是失败帧，revm 是没有地址的成功帧，debank trace 因此丢掉或保留这个节点。 | 只有 state override 能触发。 |
| **code hash 为零。** 存储里 code hash 为零的账户，`EXTCODEHASH` 在 evm2 返回空代码哈希，在 revm 返回 0。 | 只在数据异常时。 |
| **Prague 之前的 7702 委托代码。** Prague（BSC 为 Pascal）之前的区块上，evm2 把 `0xef0100…` 当普通代码执行，遇到无效指令 `0xef` 而失败，与 geth、go-bsc 一致；revm 仍跳到委托目标执行。 | 执行分叉早于 Prague、而状态里有委托代码时触发：查询历史区块时用 state override 写入委托代码，或把区块时间（或区块号）覆盖到 Prague 之前。 |
| **区块号覆盖超过 `u64` 后的 BLOCKHASH。** revm 把查询截断，能读到覆盖的哈希；evm2 返回 0。 | 只在极端覆盖时。 |
| **内存上限。** evm2 单帧内存上限 100 MiB，revm 不设上限。 | 只有 RPC gas 上限远高于默认值时才付得起。 |
| **Amsterdam 的交易 gas 总量上限。** Amsterdam（EIP-8037）下 evm2 另外把单笔交易 gas 总量限制在 2^32 - 1，revm 43 不限。 | 只有 RPC gas 上限至少 2^32 时触发。 |
| **`amsterdam_eip8246_delayed_clear_disabled`。** Amsterdam 下 revm 把清理交给调用方并保留余额；evm2 关闭 `EIP8246` 后，会销毁"在创建交易里自毁给自己"的合约的余额。 | 只有 Arc 设置，而 Arc 跑 Osaka 规则。 |
| **`gas_params`。** 不转换，使用 spec 默认值。 | Arbitrum 按每笔交易的 `ArbOS` 版本动态选择分叉及对应的 `GasParams`，OP（含 Pre-Bedrock Berlin EIP-3529 退款参数）按区块动态选择分叉及对应的 `GasParams`；其余链维持 spec 默认值。 |
| **estimateGas 的 halt 文字。** 非 OOG 的 halt 用 evm2 `InstrStop` 的文字；revm 先取链自己的 halt 原因，所以 OP 系少一层 `Base(..)`，Monad 的 ReserveBalanceViolation 显示成 OutOfFunds。 | 只差错误文字，错误码相同。主网不受影响，OP 的 `OpTxResultExt` 已保留 `Base(..)` / `PrecompileErrorWithContext(..)` / `FailedDeposit` 文字与 `op-revm` 一致，Monad 迁移时再看。 |

### trace

| 差异 | 影响范围 |
|---|---|
| **异常终止帧的 `gas_used`。** 帧以 revert 以外的原因终止时，evm2 报该帧全部 gas，revm 报终止前已消耗的 gas。 | trace 里异常终止的帧，包括成功交易里的子调用。交易层的 gas、错误码和错误相同。evm2 符合"异常终止的帧耗尽全部 gas"的 EVM 规则。 |
| **参数不足时的错误名。** 栈上参数不足的 `DUP`，revm 报 `StackOverflow`，evm2 报 `StackUnderflow`。静态上下文里参数不足的 `SSTORE`、`TSTORE`，revm 报 `StateChangeDuringStaticCall`，evm2 报 `StackUnderflow`。 | 只有手写的字节码能触发，gas 和执行结果相同。`DUP` 这种也包括顶层调用的错误文字（如 `eth_call`、estimateGas），错误码相同。 |
| **code deposit 失败。** 创建合约在 code deposit 校验失败时，evm2 的 trace output 为空，revm 保留 initcode 返回的字节。 | trace output。 |
| **`pre_traceCall` 的 struct log。** 按 evm2-inspectors（与当前 geth 一致）：Merge 后 `0x44` 叫 `PREVRANDAO`（revm 为 `DIFFICULTY`）；halt 的那一步 gas 为 0，其 SLOAD/SSTORE 不打印存储；未定义操作码写成 `opcode 0x.. not defined`。 | struct log。 |
| **struct log 里创建指令的 `gasCost`。** CREATE、CREATE2 在 evm2 只报指令自身的成本，与 geth 一致；revm 把转给 initcode 的 gas 也算进去。CALL 类指令两边相同。 | struct log。 |
| **struct log 里已预热槽的 SLOAD。** 槽已经预热时（如在 access list 里，或同一交易读过），revm 不记这次读取，`storage` 可能缺这个槽；evm2 每次都记。 | struct log。 |
| **struct log 里没有生效的写入。** 写入随子调用回滚，或因 gas 不足没有写成时，revm 之后仍显示那个值；evm2 显示槽的实际值，没读写成功过就不显示。 | struct log 的 `storage`。 |
| **struct log 里空 initcode 的创建。** CREATE、CREATE2 或创建交易的 initcode 为空时，revm 多记一步没有执行的 `STOP`，evm2 不记。 | struct log 的步数。 |
| **struct log 里的 `refund`。** 嵌套调用中，evm2 报整笔交易的累计退款（含父帧和 7702 授权的退款），与 geth 一致；revm 按帧从 0 计数，帧的退款为负时显示成接近 2^64 的数。Arc 的 evm2 不含 7702 授权的退款，交易的 gas 不受影响。 | struct log。 |
| **`pre_traceMany` 的 parity trace。** initcode 回滚的创建按调用报 `{gasUsed, output}`（revm 为 `{gasUsed, code, address}`）；部分帧错误是文字（`Stack underflow`、`Mutable Call In Static Context`、`Out of bounds`、`Contract address collision` 等），revm 是变体名；当前 spec 未激活的操作码报 `Bad instruction`（revm 为 `NotActivated`）。 | parity trace。未激活操作码只在链运行旧 spec 时出现；Arbitrum 上调用未激活或已过期的 Stylus 合约同样以 `NotActivated` 终止，顶层 `error`（`NotActivated`）和 `gasUsed` 相同，仅内层 parity trace 帧 `error` 文字为 `Bad instruction`。 |

### revm 才有、evm2 没有的 bug

以下是 main 上 revm 入口的 bug。evm2 入口结果正确，各链迁移后自然消失。

| revm 的 bug | evm2 |
|---|---|
| state override 覆盖已有合约的 `code` 时保留旧 code hash。同一请求里 code hash 相同的账户（克隆、代理、交易对）都会执行覆盖后的代码，`EXTCODEHASH` 返回旧哈希。 | 按新代码重算哈希，只影响被覆盖的账户。 |
| 关闭余额检查时，`gasPrice` 截到 `u128::MAX` 会让 `gas_limit * price` 溢出而 panic（"task panicked"）。 | 用 `U256` 计算，返回调用结果。 |
| 同一批里前一笔碰过的空账户被缓存当成已存在，之后它签的 7702 授权多计 12,500 退款（实际少收多少受退款上限限制）。 | 按空账户计算，不多退。 |
| 存储里以 `0xEF01` 开头、但不是合法 7702 委托的代码，读取时 panic（`RevmState::code` 用 `Bytecode::new_raw`）。只有没有 EIP-3541 的链或区块能部署这种代码。updater 上 panic 后停止更新，进程继续按旧高度服务。 | `Bytecode::from_stored` 按 legacy 代码读取。 |

## Arc 特有的差异

Arc 默认走 evm2 入口。

| 差异 | 影响范围 |
|---|---|
| **CallFrom 自己 gas 不足时的错误文字不同。** revm 版是 `OutOfGas(Basic)`，evm2 是 `OutOfGas(Precompile)`。 | 只有直接以 Memo 或 Multicall3From 的身份调用 CallFrom 的请求能看到。错误码和 gas 相同。 |

## Arbitrum 特有的差异

Arbitrum（`arbitrum`、`ape`、`classic`）默认仍走 revm 入口，通过 `--use-evm2-engine` 启用 evm2 入口。

| 差异 | 影响范围 |
|---|---|
| **Stylus `setTrieSlots` 在 `pre_traceCall` 中的合成 `SSTORE` 步 `gas` / `gasCost`。** Stylus WASM 合约通过 hostio 写存储时，两个入口都会向 inspector 发送合成 `SSTORE` 步以驱动 `simulateTransactions` 的状态变更记录；revm 入口在合成 `Interpreter` 中使用占位 `gas = u64::MAX`、`gasCost = 0`，evm2 入口记录该 hostio 当前实际剩余 `gas`、实际 EIP-2929 `SSTORE` `gasCost` 与累计 `refund`。 | 仅影响调用含存储写入的已激活 Stylus 合约时的 `pre_traceCall` `structLogs`。交易总 `gas`、`returnValue`、`stack`、`storage` 以及 `simulateTransactions` / `pre_traceMany` 结果完全相同。 |

## OP 特有的说明

OP（`--evm-type=op`，含 Post-Bedrock OP Stack `Bedrock..Lagoon` 及 OP Mainnet Pre-Bedrock `l2geth` `Istanbul` / `Berlin`）默认仍走 revm 入口，通过 `--use-evm2-engine` 启用 evm2 入口。在公共差异之外无新增 OP 特有差异；此外 OP 在 evm2 入口中关闭了 `BALANCE_TOP_UP`（按 `op-revm` 规则扣费并保留 `value` 下界，避免高 `maxFeePerGas` 虚增 `msg.sender.balance`），并保留了顶层 `Base(PrecompileErrorWithContext(..))` halt 文字与 Karst `MODEXP` 长度校验优先顺序。

## 共同 bug（main 上也有，在其他 PR 中修复）

evm2 入口从 revm 入口原样复制了这些代码，修复时两个入口一起改。

| bug | 位置 | 修复方向 |
|---|---|---|
| **主网 blob base fee 固定用 Cancun 参数。** blob base fee 一律按 `BlobParams::cancun()` 计算，BPO 分叉之后严重偏高。真实 blob 交易报 "blob gas price ... is greater than max fee per blob gas"，包含它的批量请求整批失败，`BLOBBASEFEE` 取值错误。 | `block_env_from_block`、`block_env_from_block_evm2`（`crates/leafage-evm-types/src/storage.rs`） | 按区块时间戳取对应分叉的 `BlobParams`（`eth_mainnet_blob_params_at`），由 RPC 层传入。 |
| **contractMultiCall 的 `0xeeee` `balanceOf` 不看本请求的 state override。** 它读存储里的状态，所以 `{ALICE: {balance: 0}}` 时返回链上余额，而同一请求里的合约读到 0。 | `debank.rs`、`evm2/debank.rs`（`wrap_storage(state.clone())`），串行和并行路径 | 从本请求的执行数据库读余额。 |
| **zkSync estimateGas 在区块号覆盖超过 `u64` 时 panic。** 客户端收到 -32603 "estimate failed"，而不是参数错误。 | `debank.rs`、`evm2/debank.rs`（`block_env.number.to()`）；zkSync 尚未迁到 evm2 | 返回参数错误。 |
| **已删除账户的旧存储能通过 `code` 覆盖读出来。** 非归档状态库在账户删除后保留存储行（`clear_storage` 是空实现）。Cancun 前自毁过的账户只覆盖 `code` 时，会读到旧的存储值，geth 读到 0。（同时覆盖 `code` 和 `stateDiff` 时两个入口都读到 0。） | `crates/leafage-evm-storage/src/db.rs` 的 `clear_storage` | 删除账户时清掉存储，或把只覆盖 `code` 的已删除账户当作新建。 |
