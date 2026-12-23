//! 单实例守卫的测试目标。主程序不生成单元测试（见 Cargo.toml），故在这里引入模块，
//! 用例写在模块自己的 `tests` 里。

// build.rs 把生成的 QML 插件也链进集成测试，得带上桥接模块，那些 C++ 入口才有着落。
#[allow(dead_code)]
#[path = "../src/bridge/mod.rs"]
mod bridge;

#[allow(dead_code)] // 主程序才用到的入口
#[path = "../src/single_instance.rs"]
mod single_instance;
