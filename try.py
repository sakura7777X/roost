import subprocess, shutil
F=0x08000000
print("chcp:", shutil.which("chcp"))
def t(name, tail, **k):
    r=subprocess.run("cmd.exe "+tail, capture_output=True, creationflags=k.pop("flags",F), stdin=subprocess.DEVNULL, **k)
    print(name, r.returncode, r.stdout, r.stderr[:200])
t("plain", '/D /S /C "chcp & echo 来"')
t("nul", '/D /S /C "chcp 65001 >nul & echo 来 & chcp"')
t("nul-newline", '/D /S /C "chcp 65001 >nul & ver >nul & echo 来"')
t("noredirect", '/D /S /C "chcp 65001 & echo 来"')
t("com", '/D /S /C "chcp.com 65001 >nul & echo 来"')
t("call", '/D /S /C "chcp 65001 >nul & call echo 来"')
t("and", '/D /S /C "chcp 65001 >nul && echo 来"')
import os
e=dict(os.environ, ROOST_LINE='echo 来 "x & y" & exit 7')
t("nested", '/D /V:ON /S /C "chcp 65001 >nul & cmd /D /S /C "!ROOST_LINE!""', env=e)
t("inherit console", '/D /S /C "chcp 65001 >nul & echo 来"', flags=0)
t("dir", '/D /S /C "chcp 65001 >nul & mkdir 来来 & dir /b"')
t("child", '/D /S /C "chcp 65001 >nul & python -c "import ctypes;print(ctypes.windll.kernel32.GetConsoleOutputCP())""')
