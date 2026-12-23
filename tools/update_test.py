# 自動更新を、この PC の中だけで試すための道具。dist にある更新情報・署名・インストーラを配る
# (先に package.ps1 で作り、sign_update.ps1 で署名しておく)
# 使い方: python tools\update_test.py <ok|slow|cut|badfile|badsig>
import http.server, os, subprocess, sys, time
D = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "dist"); INFO = "RsEditor-update.txt"
APP = os.path.join(os.environ["ProgramFiles"], "RsEditor", "RsEditor.exe")
NAMES = {"ok": "普通の更新", "slow": "遅いダウンロード (キャンセル用)", "cut": "途中で通信が切れる",
         "badfile": "インストーラが書き換えられている", "badsig": "更新情報が書き換えられている"}
mode = sys.argv[1] if len(sys.argv) > 1 else ""
if mode not in NAMES: sys.exit("ok / slow / cut / badfile / badsig のどれかを付けてください")
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        name = self.path.lstrip("/")
        p = os.path.join(D, name)
        if name not in (INFO, INFO + ".minisig") and not name.endswith("-setup.exe") or "/" in name or not os.path.isfile(p):
            return self.send_error(404)
        b = open(p, "rb").read(); exe = name.endswith(".exe")
        if mode == "badfile" and exe: b = b[:-1] + bytes([b[-1] ^ 1])
        if mode == "badsig" and name == INFO: b = b.replace(b"size=", b"size=1")
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers()
        if exe and mode == "cut": b = b[:len(b) // 2]
        n = 65536
        try:
            for i in range(0, len(b), n):
                self.wfile.write(b[i:i + n])
                if exe and mode == "slow": time.sleep(0.25)
        except OSError: print("  (接続が切られました)")
        self.close_connection = True
    def log_message(self, f, *a): print("  要求:", self.path)
if __name__ == "__main__":
    if not os.path.isfile(os.path.join(D, INFO + ".minisig")): sys.exit("先に更新情報に署名してください (sign_update.ps1)")
    if "--serve" not in sys.argv:
        if not os.path.isfile(APP): sys.exit("インストーラ版の RsEditor が入っていません")
        q = subprocess.run(["powershell", "-NoProfile", "-Command", "(Get-Process RsEditor -EA Ignore).Path"], capture_output=True, text=True).stdout
        if APP.lower() in q.lower(): sys.exit("インストーラ版の RsEditor が動いています。保存して閉じてから、もう一度実行してください")
    s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H); url = f"http://127.0.0.1:{s.server_port}/"
    print(f"[{NAMES[mode]}] 終わったら Ctrl+C を押してください", flush=True)
    if "--serve" in sys.argv: print(url, flush=True)
    else: subprocess.Popen([APP], env=dict(os.environ, RSE_UPDATE_BASE=url))
    try: s.serve_forever()
    except KeyboardInterrupt: pass
