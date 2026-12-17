"""把编译好的媒体栏插件 exe 与 package/ 目录打包为内置插件 zip。"""
import pathlib
import zipfile

root = pathlib.Path(__file__).resolve().parent
repo = root.parent.parent
exe = repo / "target" / "release" / "zephin-plugin-mediabar.exe"
out = repo / "assets" / "plugins" / "mediabar-0.1.0.zip"
if not exe.is_file():
    raise SystemExit(f"缺少插件可执行文件：{exe}（先运行 cargo build --release -p zephin-plugin-mediabar）")
out.parent.mkdir(parents=True, exist_ok=True)
pkg = root / "package"
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for path in sorted(pkg.rglob("*")):
        if path.is_file():
            z.write(path, path.relative_to(pkg).as_posix())
    z.write(exe, "plugin.exe")
print(out, out.stat().st_size)
