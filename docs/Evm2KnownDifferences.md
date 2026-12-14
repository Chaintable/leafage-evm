# evm2 入口：已知差异和共同 bug

本文列出 evm2 入口（`crates/leafage-evm-rpc/src/api_impl/evm2/`）和 revm 入口返回结果的差异，以及两个入口共有的 bug。范围是 evm2 的公共代码：引擎和 inspector、RPC 入口、配置转换、请求转交易。各链特有的差异随该链的迁移单独列出。

下面的差异都已接受，大多来自 evm2 1.0.0 和 evm2-inspectors，行为与当前的 geth、reth 一致。共同 bug 在 main 上也存在，各自单独提 PR 修复，不在迁移中修；只在 evm2 入口修复的，移到“revm 才有、evm2 没有的 bug”。

## 已接受的差异

### 执行和错误

| 差异 | 影响范围 |
|---|---|
| **按 reth 的 eth_call 处理费用（evm2 公共代码）。** 有效单价按 reth 计算：`maxPriorityFeePerGas` 缺省为 0，单价取 `min(maxFeePerGas, baseFee + tip)`；revm 只传 `maxFeePerGas` 时按 `maxFeePerGas` 计价。`maxFeePerGas` 非零但低于 base fee、或 tip 高于 `maxFeePerGas` 时，evm2 返回 -39004（文字同 evm2 `HandlerError`，如 `fee cap less than base fee: ...`），revm 照常执行。 | 所有 evm2 链的 EIP-1559 请求。只差 `GASPRICE`、扣费和错误。 |
| **主网的余额、`BASEFEE` 和默认 gas。** 关闭余额检查时，evm2 把调用方付不起的 gas 费临时借给它，执行后收回，所以只扣 `gas_used * 有效单价`，余额不够时扣到 0；revm 只扣到 0，却按足额预扣退款，余额可能比执行前还多。单价为 0 的请求在 evm2 读到 `BASEFEE` 为 0（同 reth），revm 读到区块的 base fee。省略 `gas` 且单价非零时，evm2 的 gas 上限还受 `(余额 - value) / 单价` 和区块 gas limit 限制，付不起 21000 gas 就返回 `Invalid gas limit`；revm 只取 RPC gas 上限。余额补到 `value` 的行为两边相同。 | 主网 evm2 入口。`simulateTransactions` 会把余额差带到同一批的后续交易。 |
| **主网按区块选分叉。** 不传 `--spec-id` 时，主网和 Sepolia 按区块的高度和时间戳选分叉规则；revm 固定用启动配置（默认 Osaka）。传了 `--spec-id` 两边都固定用它。 | 历史区块上的操作码、预编译、gas 规则。 |
| **没有 `to` 的 blob 或 7702 请求。** 带 blob 字段或 `authorizationList`、没有 `to` 的请求返回 -32602（`blob transaction is a create transaction` / `EIP-7702 authorization list has invalid fields`，文字同 reth）；revm 43 按合约创建执行。这两种交易都不能创建合约。 | 所有执行接口。批量接口（contractMultiCall、simulateTransactions、pre_traceMany、eth_multiCall）里只要有一项命中，整批只返回这个错误，和其他请求参数错误的处理相同。 |
| **无效交易的错误文字。** 交易校验失败时错误码与 revm 相同，文字用 evm2 `HandlerError` 的（如 `invalid chain id: expected 1, got 2`，revm 为 `invalid chain ID`）；estimateGas 的 `Invalid transaction: ..` 也打印 evm2 的变体（如 `InvalidChainId { expected: 1, got: 2 }`）。`Insufficient funds`、`Invalid nonce`、`Invalid gas limit`、`Caller gas limit more than block` 这几个固定文字不变。 | 只差错误文字，错误码相同。 |
| **校验顺序。** 多项校验同时失败时，先报的错误可能不同。例：空授权列表加错误的 chain id，evm2 报空列表，revm 报 chain id。 | 只差错误。 |
| **预编译错误原因。** 预编译以非 OOG 原因失败时，evm2 报 `PrecompileError`，revm 报 `PrecompileErrorWithContext("<原因>")`。 | 只差错误文字，错误码相同。reth 与 evm2 相同。 |
| **modexp 输入长度极大。** evm2 先扣 gas 再查 EIP-7823 的长度上限，报 -39001 `OutOfGas(Precompile)`；revm 报 -39004 `PrecompileErrorWithContext("Modexp limit all input sizes.")`。 | 两边都耗尽全部 gas。geth、reth 的检查顺序与 evm2 相同。 |
| **余额溢出。** 转账使收款方余额溢出时，evm2 截到最大值，revm halt `OverflowPayment`。 | 只有把余额覆盖到接近 `U256::MAX` 的 state override 能触发。 |
| **创建者 nonce 为 `u64::MAX` 的嵌套创建。** evm2 是失败帧，revm 是没有地址的成功帧，debank trace 因此丢掉或保留这个节点。 | 只有 state override 能触发。 |
| **code hash 为零。** 存储里 code hash 为零的账户，`EXTCODEHASH` 在 evm2 返回空代码哈希，在 revm 返回 0。 | 只在数据异常时。 |
| **区块号覆盖超过 `u64` 后的 BLOCKHASH。** revm 把查询截断，能读到覆盖的哈希；evm2 返回 0。 | 只在极端覆盖时。 |
| **内存上限。** evm2 单帧内存上限 100 MiB，revm 不设上限。 | 只有 RPC gas 上限远高于默认值时才付得起。 |
| **Amsterdam 的交易 gas 总量上限。** Amsterdam（EIP-8037）下 evm2 另外把单笔交易 gas 总量限制在 2^32 - 1，revm 43 不限。 | 只有 RPC gas 上限至少 2^32 时触发。 |
| **`amsterdam_eip8246_delayed_clear_disabled`。** Amsterdam 下 revm 把清理交给调用方并保留余额；evm2 关闭 `EIP8246` 后，会销毁"在创建交易里自毁给自己"的合约的余额。 | 只有 Arc 设置，而 Arc 跑 Osaka 规则。 |
| **`gas_params`。** 不转换，使用 spec 默认值。 | Arbitrum 按交易调整，在它迁移时处理。 |
| **estimateGas 的 halt 文字。** 非 OOG 的 halt 用 evm2 `InstrStop` 的文字；revm 先取链自己的 halt 原因，所以 OP 系少一层 `Base(..)`，Monad 的 ReserveBalanceViolation 显示成 OutOfFunds。 | 只差错误文字，错误码相同。主网不受影响，OP、Monad 迁移时再看。 |

### trace

| 差异 | 影响范围 |
|---|---|
| **异常终止帧的 `gas_used`。** 帧以 revert 以外的原因终止时，evm2 报该帧全部 gas，revm 报终止前已消耗的 gas。 | 失败交易的顶层 trace。交易层的 gas、错误码和错误相同。evm2 符合"异常终止的帧耗尽全部 gas"的 EVM 规则。 |
| **code deposit 失败。** 创建合约在 code deposit 校验失败时，evm2 的 trace output 为空，revm 保留 initcode 返回的字节。 | trace output。 |
| **`pre_traceCall` 的 struct log。** 按 evm2-inspectors（与当前 geth 一致）：Merge 后 `0x44` 叫 `PREVRANDAO`（revm 为 `DIFFICULTY`）；halt 的那一步 gas 为 0，其 SLOAD/SSTORE 不打印存储；未定义操作码写成 `opcode 0x.. not defined`。 | struct log。 |
| **struct log 里的 `refund`。** 嵌套调用中，evm2 报整笔交易的累计退款（含父帧和 7702 授权的退款），与 geth 一致；revm 按帧从 0 计数。 | struct log。 |
| **`pre_traceMany` 的 parity trace。** initcode 回滚的创建按调用报 `{gasUsed, output}`（revm 为 `{gasUsed, code, address}`）；部分帧错误是文字（`Stack underflow`、`Mutable Call In Static Context`、`Out of bounds`），revm 是变体名；当前 spec 未激活的操作码报 `Bad instruction`（revm 为 `NotActivated`）。 | parity trace。未激活操作码只在链运行旧 spec 时出现。 |

### revm 才有、evm2 没有的 bug

以下是 main 上 revm 入口的 bug。evm2 入口结果正确，各链迁移后自然消失。

| revm 的 bug | evm2 |
|---|---|
| state override 覆盖已有合约的 `code` 时保留旧 code hash。同一请求里 code hash 相同的账户（克隆、代理、交易对）都会执行覆盖后的代码，`EXTCODEHASH` 返回旧哈希。 | 按新代码重算哈希，只影响被覆盖的账户。 |
| 关闭余额检查时，`gasPrice` 截到 `u128::MAX` 会让 `gas_limit * price` 溢出而 panic（"task panicked"）。 | 用 `U256` 计算，返回调用结果。 |
| 存储里以 `0xEF01` 开头、但不是合法 7702 委托的代码，读取时 panic（`RevmState::code` 用 `Bytecode::new_raw`）。只有没有 EIP-3541 的链或区块能部署这种代码。updater 上 panic 后停止更新，进程继续按旧高度服务。 | `Bytecode::from_stored` 按 legacy 代码读取。 |
| **主网 blob base fee 固定用 Cancun 参数**（`block_env_from_block`）。BPO 分叉之后严重偏高：真实 blob 交易报 "blob gas price ... is greater than max fee per blob gas"，包含它的批量请求整批失败，`BLOBBASEFEE` 取值错误。 | 主网和 Sepolia 按区块时间戳取对应分叉的 `BlobParams`；其他链仍用 Cancun 参数。 |
| **contractMultiCall 的 `0xeeee` `balanceOf` 不看本请求的 state override**（`debank.rs` 的 `wrap_storage(state.clone())`）。`{ALICE: {balance: 0}}` 时返回链上余额，而同一请求里的合约读到 0。 | 从本请求的执行数据库读余额。 |
| **已删除账户的旧存储能通过 `code` 覆盖读出来。** 非归档状态库在账户删除后保留存储行（`clear_storage` 是空实现）。Cancun 前自毁过的账户只覆盖 `code` 时，会读到旧的存储值，geth 读到 0。 | 给存储里不存在的账户覆盖 `code` 时，把它的存储当作空。 |

## 共同 bug（main 上也有，在其他 PR 中修复）

evm2 入口从 revm 入口原样复制了这段代码，修复时两个入口一起改。

| bug | 位置 | 修复方向 |
|---|---|---|
| **zkSync estimateGas 在区块号覆盖超过 `u64` 时 panic。** 客户端收到 -32603 "estimate failed"，而不是参数错误。 | `debank.rs`、`evm2/debank.rs`（`block_env.number.to()`）；zkSync 尚未迁到 evm2 | 返回参数错误。 |
