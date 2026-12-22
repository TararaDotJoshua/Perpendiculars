namespace Perpendiculars
{
    using System;
    using System.CodeDom.Compiler;
    using System.Diagnostics;
    using System.IO;
    using System.Reflection;
    using System.Runtime.InteropServices;
    using System.Text;
    using System.Threading;
    using System.Windows.Forms;
    using Microsoft.CSharp;
    using Microsoft.Win32;

    static class Log
    {
        static readonly object turn = new object();
        static string path;

        public static void Open(string file)
        {
            path = file;
            try { File.Delete(path); } catch (IOException) { }
        }

        public static void Write(string line)
        {
            const long Longest = 1 << 20;
            lock (turn)
            {
                try
                {
                    var file = new FileInfo(path);
                    if (file.Exists && file.Length > Longest) return;
                    File.AppendAllText(path, DateTime.Now.ToString("HH:mm:ss.fff ") + line + "\r\n");
                }
                catch (IOException) { }
            }
        }
    }

    static class Program
    {
        /// What the program is made with, here and in the script on the disc.
        static readonly string[] Libraries =
        {
            "System.dll", "System.Core.dll", "System.Drawing.dll", "System.Web.Extensions.dll", "System.Windows.Forms.dll",
        };

        static string program;
        static string folder;

        [DllImport("user32.dll")]
        static extern bool SetProcessDpiAwarenessContext(IntPtr context);
        [DllImport("kernel32.dll")]
        static extern uint WTSGetActiveConsoleSessionId();
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool IsWow64Process2(IntPtr process, out ushort machine, out ushort native);

        [STAThread]
        static void Main(string[] arguments)
        {
            // Every coordinate is in real pixels.
            SetProcessDpiAwarenessContext(new IntPtr(-4));
            program = Assembly.GetExecutingAssembly().Location;
            folder = Path.GetDirectoryName(program);
            if (arguments.Length >= 2 && arguments[0] == "replace") WaitFor(int.Parse(arguments[1]));
            if (arguments.Length < 3 && IsTranslated() && StartNatively()) return;
            bool isFirst;
            using (new Mutex(true, "Local\\Perpendiculars Agent", out isFirst))
            {
                if (!isFirst) return;
                Log.Open(Path.Combine(folder, "agent.log"));
                Log.Write("build " + Host.Build + (IsTranslated() ? ", translated" : ""));
                try
                {
                    File.Delete(program + ".old");
                    Host.Load(Path.Combine(folder, "agent.cfg"));
                }
                catch (Exception error)
                {
                    Log.Write("cannot start: " + error.Message);
                    return;
                }
                AppDomain.CurrentDomain.UnhandledException += delegate(object sender, UnhandledExceptionEventArgs crash) { Crashed(crash.ExceptionObject); };
                // Those on this thread would only show a message.
                Application.SetUnhandledExceptionMode(UnhandledExceptionMode.ThrowException);
                Power.EndLast();
                Power.SetUpButton();
                var clipboard = new Clipboard();
                var windows = new Windows();
                var pointer = new Pointer();
                var apps = new Apps();
                var talk = new Thread(() => Talk(clipboard, windows, pointer, apps)) { IsBackground = true, Name = "talk" };
                talk.Start();
                Application.Run();
            }
        }

        /// Whether Windows translates this from a PC's processor, which it does by itself for programs in
        /// C#. Then this takes more time, and so does everything that `perp exec` starts from here.
        static bool IsTranslated()
        {
            const ushort Arm64 = 0xaa64;
            ushort machine, native;
            return IsWow64Process2(Process.GetCurrentProcess().Handle, out machine, out native)
                && native == Arm64 && RuntimeInformation.ProcessArchitecture != Architecture.Arm64;
        }

        /// Starts this program again without the translation. It waits until we are gone.
        static bool StartNatively()
        {
            string command = "/c start \"\" /machine arm64 \"" + program + "\" replace " + Process.GetCurrentProcess().Id + " natively";
            try
            {
                var shell = Path.Combine(Environment.SystemDirectory, "cmd.exe");
                using (Process start = Process.Start(new ProcessStartInfo(shell, command) { UseShellExecute = false, CreateNoWindow = true }))
                    return start.WaitForExit(10000) && start.ExitCode == 0;
            }
            catch (Exception) { return false; }
        }

        /// Leaves Windows as it should be, and starts again.
        static void Crashed(object error)
        {
            Log.Write("crashed: " + error);
            try { File.Copy(Path.Combine(folder, "agent.log"), Path.Combine(folder, "crash.log"), true); }
            catch (IOException) { }
            Windows.LeaveRoom();
            var self = Process.GetCurrentProcess();
            // Not over and over again.
            if (DateTime.Now - self.StartTime > TimeSpan.FromSeconds(30)) Process.Start(program, "replace " + self.Id);
            Environment.Exit(1);
        }

        static void WaitFor(int process)
        {
            try { Process.GetProcessById(process).WaitForExit(10000); }
            catch (ArgumentException) { }
        }

        /// Whether this is the user at the screen, and not another one who is signed in, too.
        static bool IsAtScreen()
        {
            return WTSGetActiveConsoleSessionId() == Process.GetCurrentProcess().SessionId;
        }

        /// Stays connected to the host for as long as the program runs.
        static void Talk(Clipboard clipboard, Windows windows, Pointer pointer, Apps apps)
        {
            string last = null;
            string tried = null;
            for (;;)
            {
                try
                {
                    if (IsAtScreen())
                        using (Link link = Host.Open("talk", null))
                        {
                            string newest = link.Welcome.Text("build");
                            if (newest != null && newest != Host.Build && newest != tried)
                            {
                                tried = newest;
                                Update(newest);
                            }
                            Log.Write("connected");
                            last = null;
                            link.Patience = 0;
                            Listen(link, clipboard, windows, pointer, apps);
                            Log.Write("the host hung up");
                        }
                }
                catch (Exception error)
                {
                    clipboard.Link = null;
                    // The same again and again helps nobody.
                    string reason = (error is AggregateException ? error.InnerException : error).Message;
                    if (reason != last) Log.Write(reason);
                    last = reason;
                }
                Thread.Sleep(2000);
            }
        }

        static void Listen(Link link, Clipboard clipboard, Windows windows, Pointer pointer, Apps apps)
        {
            SessionSwitchEventHandler leave = delegate { if (!IsAtScreen()) link.Dispose(); };
            SystemEvents.SessionSwitch += leave;
            clipboard.Link = link;
            windows.Link = link;
            pointer.Link = link;
            apps.Link = link;
            try
            {
                Message message;
                while ((message = link.Read()) != null)
                    switch (message.Text("message"))
                    {
                        case "clipboard": clipboard.HostHas(message); break;
                        case "send": clipboard.HostWants(message); break;
                        case "watch": windows.Watch(Convert.ToBoolean(message["windows"]), message.Numbers("room")); break;
                        case "screen": pointer.Watch(Convert.ToBoolean(message["watched"])); break;
                        case "window": windows.Order(message); break;
                        case "hurry": windows.Hurry(); break;
                        case "apps": Apps.List(message); break;
                        case "open": Apps.Open(message); break;
                        case "run": Runner.Start(message); break;
                    }
            }
            finally
            {
                clipboard.Link = null;
                windows.Link = null;
                pointer.Link = null;
                apps.Link = null;
                pointer.Watch(false);
                windows.Watch(false, new int[0]);
                SystemEvents.SessionSwitch -= leave;
            }
        }

        /// Turns into the host's build of this program.
        static void Update(string build)
        {
            Log.Write("updating to build " + build);
            string source;
            using (Link link = Host.Open("update", null))
                source = Encoding.UTF8.GetString(new Incoming(link).All());
            string fresh = program + ".new";
            var settings = new CompilerParameters(Libraries, fresh)
            {
                GenerateExecutable = true,
                CompilerOptions = "/target:winexe /optimize",
            };
            CompilerResults results = new CSharpCodeProvider().CompileAssemblyFromSource(settings, source);
            if (results.Errors.HasErrors)
            {
                Log.Write("the new build does not compile: " + results.Errors[0]);
                return;
            }
            // Windows lets a running program change its name, but not its content.
            File.Delete(program + ".old");
            File.Move(program, program + ".old");
            File.Move(fresh, program);
            Process.Start(program, "replace " + Process.GetCurrentProcess().Id);
            Environment.Exit(0);
        }
    }
}
