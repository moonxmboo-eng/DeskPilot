using System;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Windows.Forms;

static class Program {
    [DllImport("kernel32.dll")]
    static extern bool AttachConsole(int dwProcessId);

    [STAThread]
    static int Main(string[] args) {
        if (args.Length > 0) {
            AttachConsole(-1);
            return RunCli(args);
        }
        return LaunchGui();
    }

    static int LaunchGui() {
        try {
            string dir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\');
            string appPy = Path.Combine(dir, "deskpilot_app.pyw");
            if (!File.Exists(appPy)) {
                MessageBox.Show("Missing deskpilot_app.pyw in:\n" + dir, "DeskPilot",
                    MessageBoxButtons.OK, MessageBoxIcon.Error);
                return 1;
            }

            string pyHome = null;
            string cfgPath = Path.Combine(dir, ".venv", "pyvenv.cfg");
            if (File.Exists(cfgPath)) {
                foreach (string raw in File.ReadAllLines(cfgPath)) {
                    int eq = raw.IndexOf('=');
                    if (eq <= 0) continue;
                    string key = raw.Substring(0, eq).Trim();
                    if (string.Equals(key, "home", StringComparison.OrdinalIgnoreCase)) {
                        pyHome = raw.Substring(eq + 1).Trim();
                        break;
                    }
                }
            }

            string pywExe = null;
            bool useCustomPath = false;
            if (!string.IsNullOrEmpty(pyHome)) {
                string candidate = Path.Combine(pyHome, "pythonw.exe");
                if (File.Exists(candidate)) {
                    pywExe = candidate;
                    useCustomPath = true;
                }
            }
            if (pywExe == null) {
                string fallback = Path.Combine(dir, ".venv", "Scripts", "pythonw.exe");
                if (File.Exists(fallback)) {
                    pywExe = fallback;
                }
            }
            if (pywExe == null) {
                MessageBox.Show("Python environment (.venv) not found in:\n" + dir, "DeskPilot",
                    MessageBoxButtons.OK, MessageBoxIcon.Error);
                return 1;
            }

            var psi = new ProcessStartInfo {
                FileName = pywExe,
                Arguments = "\"" + appPy + "\"",
                WorkingDirectory = dir,
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            if (useCustomPath) {
                string sitePkgs = Path.Combine(dir, ".venv", "Lib", "site-packages");
                psi.EnvironmentVariables["PYTHONPATH"] = sitePkgs + ";" + dir;
            }
            Process.Start(psi);
            return 0;
        } catch (Exception ex) {
            MessageBox.Show("Failed to launch DeskPilot:\n" + ex.Message, "DeskPilot",
                MessageBoxButtons.OK, MessageBoxIcon.Error);
            return 1;
        }
    }

    static string ExtractJsonString(string json, string key) {
        var m = Regex.Match(json, "\"" + Regex.Escape(key) + "\"\\s*:\\s*\"([^\"]+)\"");
        return m.Success ? m.Groups[1].Value : null;
    }

    static string CallRpc(string url, string token, string bodyJson) {
        var req = (HttpWebRequest)WebRequest.Create(url.TrimEnd('/') + "/rpc");
        req.Method = "POST";
        req.Proxy = null;
        req.Timeout = 35000;
        req.ContentType = "application/json; charset=utf-8";
        req.Headers["Authorization"] = "Bearer " + token;
        byte[] bytes = Encoding.UTF8.GetBytes(bodyJson);
        req.ContentLength = bytes.Length;
        using (var s = req.GetRequestStream()) {
            s.Write(bytes, 0, bytes.Length);
        }
        using (var resp = (HttpWebResponse)req.GetResponse())
        using (var reader = new StreamReader(resp.GetResponseStream(), Encoding.UTF8)) {
            return reader.ReadToEnd();
        }
    }

    static int RunCli(string[] args) {
        try {
            string dir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\');
            string stateFile = Path.Combine(dir, ".daemon.json");
            if (!File.Exists(stateFile)) {
                string localApp = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
                stateFile = Path.Combine(localApp, "DeskPilot", "daemon.json");
            }
            if (!File.Exists(stateFile)) {
                Console.WriteLine("{\"ok\":false,\"error\":\"DeskPilot.exe GUI is not running. Double-click DeskPilot.exe first.\"}");
                return 1;
            }
            string stateJson = File.ReadAllText(stateFile, Encoding.UTF8);
            string url = ExtractJsonString(stateJson, "url");
            string token = ExtractJsonString(stateJson, "token");
            if (string.IsNullOrEmpty(url) || string.IsNullOrEmpty(token)) {
                Console.WriteLine("{\"ok\":false,\"error\":\"Invalid daemon.json\"}");
                return 1;
            }

            string cmd = args[0].ToLowerInvariant();
            string payload;
            if (cmd == "status") {
                payload = "{\"tool\":\"desktop_status\",\"arguments\":{}}";
            } else if (cmd == "screen" || cmd == "observe") {
                payload = "{\"tool\":\"desktop_observe\",\"arguments\":{}}";
            } else if (cmd == "stop") {
                payload = "{\"tool\":\"desktop_stop\",\"arguments\":{}}";
            } else if (cmd == "arm") {
                payload = "{\"tool\":\"desktop_request_control\",\"arguments\":{}}";
            } else if (cmd == "listen") {
                payload = "{\"tool\":\"desktop_listen\",\"arguments\":{}}";
            } else if (cmd == "run" && args.Length >= 2) {
                string actionsJson = args[1];
                if (File.Exists(actionsJson)) {
                    actionsJson = File.ReadAllText(actionsJson, Encoding.UTF8);
                }
                payload = "{\"tool\":\"desktop_act_batch\",\"arguments\":{\"actions\":" + actionsJson + "}}";
            } else {
                Console.WriteLine("{\"ok\":false,\"error\":\"Usage: DeskPilot.exe [status|screen|run <actions_json_or_file>|arm|stop|listen]\"}");
                return 2;
            }

            string resp = CallRpc(url, token, payload);
            if (cmd == "screen" || cmd == "observe") {
                // Strip huge png_b64 from CLI stdout; full image is already saved at image_path.
                resp = Regex.Replace(resp, ",\\s*\"png_b64\"\\s*:\\s*\"[^\"]*\"", "");
            }
            Console.WriteLine(resp);
            return 0;
        } catch (Exception ex) {
            string msg = ex.Message.Replace("\\", "\\\\").Replace("\"", "\\\"");
            Console.WriteLine("{\"ok\":false,\"error\":\"" + msg + "\"}");
            return 1;
        }
    }
}
