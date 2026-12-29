// TokiyoFall Native Windows Tray + Click-Through HUD Overlay Host (C# 5 / .NET 4.x)
// Compile cleanly on any Windows 10/11 machine with zero NuGet packages:
//   csc.exe /target:winexe /optimize+ /out:TokiyoFall.exe TokiyoFallWin.cs
//     /r:System.dll /r:System.Drawing.dll /r:System.Windows.Forms.dll /r:System.Web.Extensions.dll

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.IO;
using System.Net;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Forms;

namespace TokiyoFallWin
{
    internal static class Native
    {
        public const int WS_EX_LAYERED = 0x00080000;
        public const int WS_EX_TRANSPARENT = 0x00000020;
        public const int WS_EX_TOPMOST = 0x00000008;
        public const int WS_EX_TOOLWINDOW = 0x00000080;
        public const int WS_EX_NOACTIVATE = 0x08000000;

        public const int WM_HOTKEY = 0x0312;
        public const uint MOD_ALT = 0x0001;
        public const uint MOD_SHIFT = 0x0004;
        public const uint MOD_NOREPEAT = 0x4000;
        public const uint VK_SPACE = 0x20;

        [DllImport("user32.dll")]
        public static extern bool SetProcessDPIAware();

        [DllImport("user32.dll")]
        public static extern bool RegisterHotKey(IntPtr hWnd, int id, uint fsModifiers, uint vk);

        [DllImport("user32.dll")]
        public static extern bool UnregisterHotKey(IntPtr hWnd, int id);
    }

    internal sealed class HighlightBox
    {
        public RectangleF Bounds;
        public string Label;
        public DateTime ExpiresAt;
    }

    internal sealed class ClickRipple
    {
        public PointF Center;
        public DateTime CreatedAt;
        public DateTime ExpiresAt;
    }

    internal sealed class OverlayForm : Form
    {
        private readonly object _sync = new object();
        private readonly List<HighlightBox> _boxes = new List<HighlightBox>();
        private readonly List<ClickRipple> _ripples = new List<ClickRipple>();
        private readonly System.Windows.Forms.Timer _animTimer;

        public OverlayForm()
        {
            FormBorderStyle = FormBorderStyle.None;
            ShowInTaskbar = false;
            TopMost = true;
            StartPosition = FormStartPosition.Manual;
            Bounds = SystemInformation.VirtualScreen;
            BackColor = Color.FromArgb(255, 1, 2, 3);
            TransparencyKey = BackColor;
            DoubleBuffered = true;

            _animTimer = new System.Windows.Forms.Timer();
            _animTimer.Interval = 33;
            _animTimer.Tick += OnTick;
        }

        protected override bool ShowWithoutActivation
        {
            get { return true; }
        }

        protected override CreateParams CreateParams
        {
            get
            {
                CreateParams cp = base.CreateParams;
                cp.ExStyle |= Native.WS_EX_LAYERED
                            | Native.WS_EX_TRANSPARENT
                            | Native.WS_EX_TOPMOST
                            | Native.WS_EX_TOOLWINDOW
                            | Native.WS_EX_NOACTIVATE;
                return cp;
            }
        }

        public void AddHighlight(float x, float y, float w, float h, string label, int durationMs)
        {
            if (InvokeRequired)
            {
                BeginInvoke(new Action(delegate { AddHighlight(x, y, w, h, label, durationMs); }));
                return;
            }
            lock (_sync)
            {
                _boxes.Add(new HighlightBox
                {
                    Bounds = new RectangleF(x, y, w, h),
                    Label = label ?? "",
                    ExpiresAt = DateTime.UtcNow.AddMilliseconds(Math.Max(300, durationMs))
                });
            }
            Bounds = SystemInformation.VirtualScreen;
            EnsureRunning();
        }

        public void AddClickRipple(float x, float y)
        {
            if (InvokeRequired)
            {
                BeginInvoke(new Action(delegate { AddClickRipple(x, y); }));
                return;
            }
            DateTime now = DateTime.UtcNow;
            lock (_sync)
            {
                _ripples.Add(new ClickRipple
                {
                    Center = new PointF(x, y),
                    CreatedAt = now,
                    ExpiresAt = now.AddMilliseconds(600)
                });
            }
            Bounds = SystemInformation.VirtualScreen;
            EnsureRunning();
        }

        private void EnsureRunning()
        {
            if (!Visible)
            {
                Show();
            }
            if (!_animTimer.Enabled)
            {
                _animTimer.Start();
            }
            Invalidate();
        }

        private void OnTick(object sender, EventArgs e)
        {
            DateTime now = DateTime.UtcNow;
            bool anyLeft;
            lock (_sync)
            {
                _boxes.RemoveAll(delegate(HighlightBox b) { return b.ExpiresAt <= now; });
                _ripples.RemoveAll(delegate(ClickRipple r) { return r.ExpiresAt <= now; });
                anyLeft = _boxes.Count > 0 || _ripples.Count > 0;
            }
            if (!anyLeft)
            {
                _animTimer.Stop();
                Hide();
            }
            else
            {
                Invalidate();
            }
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            int offsetX = Bounds.Left;
            int offsetY = Bounds.Top;
            DateTime now = DateTime.UtcNow;

            lock (_sync)
            {
                for (int i = 0; i < _boxes.Count; i++)
                {
                    HighlightBox b = _boxes[i];
                    RectangleF rect = new RectangleF(
                        b.Bounds.X - offsetX,
                        b.Bounds.Y - offsetY,
                        Math.Max(16f, b.Bounds.Width),
                        Math.Max(16f, b.Bounds.Height));

                    using (Pen pen = new Pen(Color.FromArgb(240, 62, 230, 255), 3f))
                    {
                        g.DrawRectangle(pen, rect.X, rect.Y, rect.Width, rect.Height);
                    }
                    if (!string.IsNullOrEmpty(b.Label))
                    {
                        using (Font f = new Font("Segoe UI", 9.5f, FontStyle.Bold))
                        using (Brush bg = new SolidBrush(Color.FromArgb(230, 14, 16, 26)))
                        using (Brush fg = new SolidBrush(Color.FromArgb(255, 110, 240, 255)))
                        {
                            SizeF sz = g.MeasureString(b.Label, f);
                            float ly = Math.Max(4f, rect.Y - sz.Height - 4f);
                            g.FillRectangle(bg, rect.X, ly, sz.Width + 10f, sz.Height + 2f);
                            g.DrawString(b.Label, f, fg, rect.X + 5f, ly + 1f);
                        }
                    }
                }

                for (int i = 0; i < _ripples.Count; i++)
                {
                    ClickRipple r = _ripples[i];
                    double totalMs = (r.ExpiresAt - r.CreatedAt).TotalMilliseconds;
                    double elapsedMs = (now - r.CreatedAt).TotalMilliseconds;
                    float t = (float)Math.Max(0.0, Math.Min(1.0, elapsedMs / Math.Max(1.0, totalMs)));
                    float radius = 10f + t * 38f;
                    int alpha = (int)((1.0f - t) * 230);
                    if (alpha <= 5) continue;

                    using (Pen pen = new Pen(Color.FromArgb(alpha, 62, 230, 255), 3.2f))
                    {
                        g.DrawEllipse(
                            pen,
                            (r.Center.X - offsetX) - radius,
                            (r.Center.Y - offsetY) - radius,
                            radius * 2f,
                            radius * 2f);
                    }
                }
            }
        }
    }

    internal sealed class HostContext : ApplicationContext
    {
        private readonly NotifyIcon _tray;
        private readonly OverlayForm _overlay;
        private readonly HotkeyWindow _hotkeyWindow;
        private readonly Process _backend;
        private readonly JavaScriptSerializer _json = new JavaScriptSerializer();
        private volatile string _baseUrl;
        private volatile bool _exiting;

        private sealed class HotkeyWindow : Form
        {
            private readonly HostContext _owner;
            public HotkeyWindow(HostContext owner)
            {
                _owner = owner;
                ShowInTaskbar = false;
                WindowState = FormWindowState.Minimized;
                FormBorderStyle = FormBorderStyle.None;
                Opacity = 0;
            }
            protected override void SetVisibleCore(bool value)
            {
                if (!IsHandleCreated)
                {
                    CreateHandle();
                }
                base.SetVisibleCore(false);
            }
            protected override void WndProc(ref Message m)
            {
                if (m.Msg == Native.WM_HOTKEY)
                {
                    int id = m.WParam.ToInt32();
                    if (id == 1)
                    {
                        _owner.OpenDesktopWindow();
                    }
                    else if (id == 2)
                    {
                        _owner.CancelAllTasks();
                    }
                }
                base.WndProc(ref m);
            }
        }

        public HostContext()
        {
            _overlay = new OverlayForm();
            _hotkeyWindow = new HotkeyWindow(this);
            Native.RegisterHotKey(_hotkeyWindow.Handle, 1, Native.MOD_ALT | Native.MOD_NOREPEAT, Native.VK_SPACE);
            Native.RegisterHotKey(_hotkeyWindow.Handle, 2, Native.MOD_ALT | Native.MOD_SHIFT | Native.MOD_NOREPEAT, Native.VK_SPACE);

            ContextMenuStrip menu = new ContextMenuStrip();
            menu.Items.Add("Open TokiyoFall HUD (Alt+Space)", null, delegate { OpenDesktopWindow(); });
            menu.Items.Add("Stop Active Tasks (Alt+Shift+Space)", null, delegate { CancelAllTasks(); });
            menu.Items.Add(new ToolStripSeparator());
            menu.Items.Add("Quit TokiyoFall", null, delegate { ShutdownAndExit(); });

            _tray = new NotifyIcon();
            _tray.Text = "TokiyoFall Desktop Assistant";
            _tray.Icon = BuildOrbIcon();
            _tray.ContextMenuStrip = menu;
            _tray.DoubleClick += delegate { OpenDesktopWindow(); };
            _tray.Visible = true;

            _backend = StartRustDesktopBackend();
        }

        private static Icon BuildOrbIcon()
        {
            using (Bitmap bmp = new Bitmap(32, 32))
            using (Graphics g = Graphics.FromImage(bmp))
            {
                g.SmoothingMode = SmoothingMode.AntiAlias;
                g.Clear(Color.Transparent);
                using (LinearGradientBrush br = new LinearGradientBrush(
                    new Point(0, 0),
                    new Point(32, 32),
                    Color.FromArgb(255, 62, 230, 255),
                    Color.FromArgb(255, 165, 92, 255)))
                {
                    g.FillEllipse(br, 3, 3, 26, 26);
                }
                using (Brush inner = new SolidBrush(Color.FromArgb(190, 255, 255, 255)))
                {
                    g.FillEllipse(inner, 10, 9, 10, 10);
                }
                return Icon.FromHandle(bmp.GetHicon());
            }
        }

        private static string FindBackendBinary()
        {
            string exeDir = AppDomain.CurrentDomain.BaseDirectory;
            string[] candidates = new string[]
            {
                Path.Combine(exeDir, "tokiyofall.exe"),
                Path.Combine(exeDir, "..", "..", "target", "release", "tokiyofall.exe"),
                Path.Combine(Directory.GetCurrentDirectory(), "tokiyofall.exe"),
                Path.Combine(Directory.GetCurrentDirectory(), "target", "release", "tokiyofall.exe"),
                "tokiyofall.exe"
            };
            for (int i = 0; i < candidates.Length; i++)
            {
                string c = Path.GetFullPath(candidates[i]);
                if (File.Exists(c)) return c;
            }
            return "tokiyofall.exe";
        }

        private Process StartRustDesktopBackend()
        {
            string bin = FindBackendBinary();
            ProcessStartInfo psi = new ProcessStartInfo();
            psi.FileName = bin;
            psi.Arguments = "desktop --no-browser --port 0";
            psi.UseShellExecute = false;
            psi.CreateNoWindow = true;
            psi.RedirectStandardOutput = true;
            psi.RedirectStandardError = true;
            psi.StandardOutputEncoding = Encoding.UTF8;

            Process proc = new Process();
            proc.StartInfo = psi;
            proc.EnableRaisingEvents = true;
            proc.OutputDataReceived += OnBackendStdout;
            proc.Exited += delegate
            {
                if (!_exiting)
                {
                    _tray.ShowBalloonTip(2000, "TokiyoFall", "Backend exited unexpectedly.", ToolTipIcon.Warning);
                }
            };
            proc.Start();
            proc.BeginOutputReadLine();
            proc.BeginErrorReadLine();
            return proc;
        }

        private void OnBackendStdout(object sender, DataReceivedEventArgs e)
        {
            if (string.IsNullOrEmpty(e.Data)) return;
            const string prefix = "TOKIYOFALL_DESKTOP_URL=";
            if (e.Data.StartsWith(prefix, StringComparison.Ordinal))
            {
                string url = e.Data.Substring(prefix.Length).Trim();
                _baseUrl = url;
                Thread sseThread = new Thread(delegate() { RunSseLoop(url); });
                sseThread.IsBackground = true;
                sseThread.Start();
                OpenDesktopWindow();
            }
        }

        private void RunSseLoop(string baseUrl)
        {
            while (!_exiting)
            {
                try
                {
                    HttpWebRequest req = (HttpWebRequest)WebRequest.Create(baseUrl + "/api/events");
                    req.Timeout = Timeout.Infinite;
                    req.ReadWriteTimeout = Timeout.Infinite;
                    using (WebResponse resp = req.GetResponse())
                    using (Stream stream = resp.GetResponseStream())
                    using (StreamReader reader = new StreamReader(stream, Encoding.UTF8))
                    {
                        string line;
                        while (!_exiting && (line = reader.ReadLine()) != null)
                        {
                            if (!line.StartsWith("data:", StringComparison.Ordinal)) continue;
                            string json = line.Substring(5).Trim();
                            if (string.IsNullOrEmpty(json)) continue;
                            HandleSseEvent(json);
                        }
                    }
                }
                catch
                {
                    Thread.Sleep(1000);
                }
            }
        }

        private void HandleSseEvent(string rawJson)
        {
            try
            {
                Dictionary<string, object> ev = _json.Deserialize<Dictionary<string, object>>(rawJson);
                if (ev == null || !ev.ContainsKey("type")) return;
                string kind = Convert.ToString(ev["type"]);
                if (kind == "overlay_highlight" && ev.ContainsKey("rect"))
                {
                    Dictionary<string, object> r = ev["rect"] as Dictionary<string, object>;
                    if (r != null)
                    {
                        float x = Convert.ToSingle(r["x"]);
                        float y = Convert.ToSingle(r["y"]);
                        float w = Convert.ToSingle(r["width"]);
                        float h = Convert.ToSingle(r["height"]);
                        string lbl = ev.ContainsKey("label") ? Convert.ToString(ev["label"]) : "";
                        int dur = ev.ContainsKey("duration_ms") ? Convert.ToInt32(ev["duration_ms"]) : 900;
                        _overlay.AddHighlight(x, y, w, h, lbl, dur);
                    }
                }
                else if (kind == "overlay_click")
                {
                    float x = ev.ContainsKey("x") ? Convert.ToSingle(ev["x"]) : 0f;
                    float y = ev.ContainsKey("y") ? Convert.ToSingle(ev["y"]) : 0f;
                    _overlay.AddClickRipple(x, y);
                }
            }
            catch
            {
            }
        }

        public void OpenDesktopWindow()
        {
            string url = _baseUrl;
            if (string.IsNullOrEmpty(url)) return;

            string appArg = "--app=" + url;
            string[] browsers = new string[]
            {
                Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFilesX86), "Microsoft\\Edge\\Application\\msedge.exe"),
                Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), "Microsoft\\Edge\\Application\\msedge.exe"),
                Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Microsoft\\Edge\\Application\\msedge.exe"),
                Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.ProgramFiles), "Google\\Chrome\\Application\\chrome.exe"),
                Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Google\\Chrome\\Application\\chrome.exe")
            };
            for (int i = 0; i < browsers.Length; i++)
            {
                if (File.Exists(browsers[i]))
                {
                    try
                    {
                        Process.Start(browsers[i], appArg + " --window-size=440,620");
                        return;
                    }
                    catch { }
                }
            }
            try
            {
                Process.Start(url);
            }
            catch { }
        }

        public void CancelAllTasks()
        {
            PostAction("{\"type\":\"cancel\"}");
        }

        private void PostAction(string jsonPayload)
        {
            string url = _baseUrl;
            if (string.IsNullOrEmpty(url)) return;
            ThreadPool.QueueUserWorkItem(delegate
            {
                try
                {
                    HttpWebRequest req = (HttpWebRequest)WebRequest.Create(url + "/api/action");
                    req.Method = "POST";
                    req.ContentType = "application/json";
                    byte[] data = Encoding.UTF8.GetBytes(jsonPayload);
                    req.ContentLength = data.Length;
                    using (Stream reqStream = req.GetRequestStream())
                    {
                        reqStream.Write(data, 0, data.Length);
                    }
                    using (req.GetResponse()) { }
                }
                catch { }
            });
        }

        private void ShutdownAndExit()
        {
            _exiting = true;
            Native.UnregisterHotKey(_hotkeyWindow.Handle, 1);
            Native.UnregisterHotKey(_hotkeyWindow.Handle, 2);
            PostAction("{\"type\":\"quit\"}");
            Thread.Sleep(150);
            try
            {
                if (_backend != null && !_backend.HasExited)
                {
                    _backend.Kill();
                }
            }
            catch { }
            _tray.Visible = false;
            _tray.Dispose();
            _overlay.Close();
            _hotkeyWindow.Close();
            ExitThread();
        }
    }

    internal static class Program
    {
        [STAThread]
        public static void Main()
        {
            Native.SetProcessDPIAware();
            Application.EnableVisualStyles();
            Application.SetCompatibleTextRenderingDefault(false);
            Application.Run(new HostContext());
        }
    }
}
