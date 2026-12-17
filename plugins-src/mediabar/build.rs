fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    // 关键：声明 Windows 8+/10/11 兼容性（supportedOS）。
    // 没有这份清单时，CreateWindowExW 创建 WS_EX_LAYERED 的子窗口（任务栏媒体栏）会失败
    // （实测返回 ERROR_INVALID_HANDLE / 0x80070006）；有了它才能把分层窗口挂成任务栏子窗口。
    let manifest = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.1.0.0" processorArchitecture="amd64" name="ZephinMediaBar" type="win32"/>
  <description>Zephin Media Bar</description>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
      <supportedOS Id="{4f476546-9378-4c5f-9a3a-0b64d9c7b4f1}"/>
    </application>
  </compatibility>
  <asmv3:application xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
  </trustInfo>
</assembly>"#;

    let mut res = winresource::WindowsResource::new();
    res.set_manifest(manifest);
    res.set("ProductName", "Zephin Media Bar");
    res.set("FileDescription", "Zephin Media Bar");
    res.set("LegalCopyright", "Zephin Media Bar");
    if let Err(err) = res.compile() {
        eprintln!("winresource compile failed: {err}");
    }
}
