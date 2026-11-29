fn main() {
    println!("cargo:rerun-if-changed=assets/windows/mirra-pc.rc");
    println!("cargo:rerun-if-changed=assets/icon/mirra-pc.ico");

    // 仅在目标为 Windows 时把图标嵌入 mirra-pc.exe（资源管理器 / 任务栏显示）
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/windows/mirra-pc.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("编译 Windows 图标资源失败");
    }
}
