//! 本包的通道测试（`im_slack`、`im_feishu`）共用、但 `zx-testing` crate 放不下的东西：它们用到
//! `zx-im` 的类型，而 `zx-testing` 不依赖 `zx-im`。其他辅助（例如假的聊天平台）在 `zx-testing` 中。
//!
//! - `im`：让通道对接 IM 服务运行，以及消息所在的位置

pub(crate) mod im;
