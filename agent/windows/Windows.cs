namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.Diagnostics;
    using System.Runtime.InteropServices;
    using System.Text;
    using System.Threading;
    using System.Windows.Forms;
    using Microsoft.Win32;

    /// Tells the host about every window, from the front to the back, whenever something changes, and
    /// does what the host wants with them. Lives on the main thread, because Windows calls it there.
    sealed class Windows : Control
    {
        const uint FirstEvent = 0x0003, LastSystemEvent = 0x0017;
        const uint DesktopSwitch = 0x0020;
        const uint FirstObjectEvent = 0x8000, LastObjectEvent = 0x8018;
        const uint OutOfContext = 0, SkipOwnProcess = 2;
        const uint MinimizeStart = 0x0016;

        delegate void WinEvent(IntPtr hook, uint kind, IntPtr window, int part, int child, uint thread, uint time);
        delegate bool EachWindow(IntPtr window, IntPtr more);

        [StructLayout(LayoutKind.Sequential)]
        struct Rect
        {
            public int Left, Top, Right, Bottom;
        }

        [DllImport("user32.dll")]
        static extern IntPtr SetWinEventHook(uint first, uint last, IntPtr module, WinEvent call, uint process, uint thread, uint flags);
        [DllImport("user32.dll")]
        static extern bool UnhookWinEvent(IntPtr hook);
        [DllImport("user32.dll")]
        static extern bool EnumWindows(EachWindow call, IntPtr more);
        [DllImport("user32.dll")]
        static extern bool IsWindowVisible(IntPtr window);
        [DllImport("user32.dll")]
        static extern bool IsIconic(IntPtr window);
        [DllImport("user32.dll")]
        static extern bool IsZoomed(IntPtr window);
        [DllImport("user32.dll")]
        static extern IntPtr GetForegroundWindow();
        [DllImport("user32.dll")]
        static extern IntPtr GetWindow(IntPtr window, uint which);
        [DllImport("user32.dll")]
        static extern IntPtr GetAncestor(IntPtr window, uint which);
        [DllImport("user32.dll")]
        static extern bool GetWindowRect(IntPtr window, out Rect area);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        static extern int GetWindowText(IntPtr window, StringBuilder text, int length);
        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        static extern int GetClassName(IntPtr window, StringBuilder text, int length);
        [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")]
        static extern IntPtr GetWindowLongPtr(IntPtr window, int which);
        [DllImport("user32.dll")]
        static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
        [DllImport("dwmapi.dll")]
        static extern int DwmGetWindowAttribute(IntPtr window, uint which, out Rect value, int size);
        [DllImport("dwmapi.dll")]
        static extern int DwmGetWindowAttribute(IntPtr window, uint which, out uint value, int size);
        [DllImport("kernel32.dll")]
        static extern IntPtr OpenProcess(uint rights, bool inherit, uint process);
        [DllImport("kernel32.dll")]
        static extern bool CloseHandle(IntPtr handle);
        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        static extern bool QueryFullProcessImageName(IntPtr process, uint flags, StringBuilder name, ref uint length);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        static extern IntPtr FindWindow(string kind, string title);
        [DllImport("user32.dll")]
        static extern bool ShowWindow(IntPtr window, int how);
        [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW")]
        static extern bool SystemParametersInfo(uint what, uint more, ref Rect area, uint how);
        [StructLayout(LayoutKind.Sequential)]
        struct Animation
        {
            public int Size, Minimize;
        }

        [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW")]
        static extern bool SystemParametersInfo(uint what, uint more, ref Animation how, uint tell);
        [DllImport("user32.dll")]
        static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint rights);
        [DllImport("user32.dll")]
        static extern bool CloseDesktop(IntPtr desktop);
        [DllImport("user32.dll", CharSet = CharSet.Unicode, EntryPoint = "GetUserObjectInformationW")]
        static extern bool GetUserObjectInformation(IntPtr thing, int which, StringBuilder text, int bytes, out int needed);
        [StructLayout(LayoutKind.Sequential)]
        struct ThreadState
        {
            public int Size;
            public uint Flags;
            public IntPtr Active, Focus, Capture, MenuOwner, Moved, Caret;
            public Rect CaretArea;
        }

        [StructLayout(LayoutKind.Sequential)]
        struct CursorState
        {
            public int Size;
            public uint Flags;
            public IntPtr Shape;
            public int X, Y;
        }

        [DllImport("user32.dll", EntryPoint = "GetGUIThreadInfo")]
        static extern bool GetThreadState(uint thread, ref ThreadState state);
        [DllImport("user32.dll", EntryPoint = "GetCursorInfo")]
        static extern bool GetCursorState(ref CursorState state);
        [DllImport("user32.dll", EntryPoint = "LoadCursorW")]
        static extern IntPtr LoadCursor(IntPtr module, IntPtr name);
        [DllImport("user32.dll")]
        static extern bool SetForegroundWindow(IntPtr window);
        [DllImport("user32.dll")]
        static extern bool ShowWindowAsync(IntPtr window, int how);
        [DllImport("user32.dll")]
        static extern bool PostMessage(IntPtr window, uint message, IntPtr first, IntPtr second);
        [DllImport("user32.dll")]
        static extern bool SetWindowPos(IntPtr window, IntPtr after, int left, int top, int width, int height, uint how);
        [DllImport("user32.dll")]
        static extern uint GetDpiForWindow(IntPtr window);
        [DllImport("user32.dll")]
        static extern short GetAsyncKeyState(int key);
        [DllImport("user32.dll")]
        static extern void mouse_event(uint what, int x, int y, uint data, IntPtr extra);
        [DllImport("dwmapi.dll")]
        static extern int DwmFlush();
        /// So that sleeping for a millisecond takes one, and not sixteen.
        [DllImport("winmm.dll")]
        static extern uint timeBeginPeriod(uint milliseconds);
        [DllImport("winmm.dll")]
        static extern uint timeEndPeriod(uint milliseconds);

        /// The connection for messages, if there is one.
        public volatile Link Link;
        readonly WinEvent call;
        readonly List<IntPtr> hooks = new List<IntPtr>();
        /// Many things happen at once when a window moves. One list for all of them is enough.
        readonly AutoResetEvent happened = new AutoResetEvent(false);
        volatile bool isSoon;
        readonly System.Windows.Forms.Timer later = new System.Windows.Forms.Timer { Interval = 250 };
        /// How often there was made room lately, and when for the last time.
        int tries;
        readonly Stopwatch lastTry = new Stopwatch();
        readonly Dictionary<uint, string> programs = new Dictionary<uint, string>();
        string last;
        volatile bool isLocked;
        /// Where windows should be, if the host shows them among its own.
        Rect? room;
        IntPtr moved;
        /// A window that Windows is about to minimize, and since when.
        IntPtr leaving;
        readonly Stopwatch left = new Stopwatch();
        /// The width and the height of every window that the host knows. Never changes, but there is
        /// another one for each list.
        volatile Dictionary<IntPtr, long> sizes = new Dictionary<IntPtr, long>();
        readonly AutoResetEvent hurry = new AutoResetEvent(false);
        bool isNow;
        readonly Newest news = new Newest();
        readonly Popups popups;

        public Windows()
        {
            CreateHandle();
            popups = new Popups(delegate { BeginInvoke((Action)delegate { if (hooks.Count > 0) LookSoon(); }); });
            // The garbage collector does not know that Windows still has it.
            call = delegate(IntPtr hook, uint kind, IntPtr window, int part, int child, uint thread, uint time)
            {
                // Only windows themselves, not the pointer, scroll bars and the like.
                bool isWindow = window != IntPtr.Zero && part == 0 && child == 0;
                if (!isWindow && kind != DesktopSwitch) return;
                if (kind == MinimizeStart)
                {
                    leaving = window;
                    left.Restart();
                }
                bool isUrgent = !isSoon || IsUrgent(kind, window);
                LookSoon();
                if (isUrgent) LookNow();
            };
            SystemEvents.SessionSwitch += delegate(object sender, SessionSwitchEventArgs change)
            {
                if (change.Reason == SessionSwitchReason.SessionLock) isLocked = true;
                else if (change.Reason == SessionSwitchReason.SessionUnlock) isLocked = false;
                else return;
                BeginInvoke((Action)delegate { if (hooks.Count > 0) Look(); });
            };
            // Among other things, when somebody else changes the room for windows.
            SystemEvents.UserPreferenceChanged += delegate { LookSoon(); };
            new Thread(WaitForPictures) { IsBackground = true, Priority = ThreadPriority.AboveNormal }.Start();
            new Thread(WatchClosely) { IsBackground = true, Priority = ThreadPriority.AboveNormal }.Start();
            later.Tick += delegate { later.Stop(); if (hooks.Count > 0) Look(); };
        }

        /// Whether the host wants to hear about them. With a room, it shows them among its own.
        public void Watch(bool isWanted, int[] room)
        {
            BeginInvoke((Action)delegate
            {
                last = null;
                bool hadRoom = this.room.HasValue;
                this.room = null;
                if (isWanted && room.Length == 4)
                    this.room = new Rect { Left = room[0], Top = room[1], Right = room[0] + room[2], Bottom = room[1] + room[3] };
                if (hadRoom && !this.room.HasValue) LeaveRoom();
                if (this.room.HasValue)
                {
                    popups.Start();
                    SetAnimations(false);
                }
                foreach (IntPtr hook in hooks) UnhookWinEvent(hook);
                hooks.Clear();
                if (!isWanted) return;
                foreach (uint[] range in new[] { new[] { FirstEvent, LastSystemEvent }, new[] { DesktopSwitch, DesktopSwitch }, new[] { FirstObjectEvent, LastObjectEvent } })
                    hooks.Add(SetWinEventHook(range[0], range[1], IntPtr.Zero, call, 0, 0, OutOfContext | SkipOwnProcess));
                LookSoon();
            });
        }

        void LookSoon()
        {
            if (isSoon) return;
            isSoon = true;
            happened.Set();
        }

        /// Whether a window comes, goes, becomes another size, or is about to be moved. The host has to
        /// know that before Windows shows it. Otherwise it would show the desktop where the window has
        /// just been.
        bool IsUrgent(uint kind, IntPtr window)
        {
            const uint MoveStart = 0x000A, MinimizeEnd = 0x0017, Destroy = 0x8001, Show = 0x8002, Hide = 0x8003;
            const uint Cloaked = 0x8017, Uncloaked = 0x8018, Root = 2;
            switch (kind)
            {
                case MoveStart:
                case MinimizeStart:
                case MinimizeEnd:
                    return true;
                case Show:
                case Uncloaked:
                    return GetAncestor(window, Root) == window;
                case Destroy:
                case Hide:
                case Cloaked:
                    return sizes.ContainsKey(window);
                default:
                    // Some say so much later that they have been minimized. But then they have
                    // another size already.
                    long size;
                    return sizes.TryGetValue(window, out size) && IsOther(window, size);
            }
        }

        static bool IsOther(IntPtr window, long size)
        {
            Rect area;
            return GetWindowRect(window, out area) && SizeOf(area) != size;
        }

        static long SizeOf(Rect area)
        {
            return (long)(area.Right - area.Left) << 32 | (uint)(area.Bottom - area.Top);
        }

        /// After everything else that has happened by now.
        void LookNow()
        {
            if (isNow) return;
            isNow = true;
            BeginInvoke((Action)delegate
            {
                isNow = false;
                if (hooks.Count > 0) Look();
            });
        }

        /// Something is about to happen to a window, maybe.
        public void Hurry()
        {
            if (room.HasValue) hurry.Set();
        }

        /// Windows says that a window has another size only after its program has drawn it like that.
        /// By then, everybody can see it. So for a moment, this looks all the time.
        void WatchClosely()
        {
            const int Moment = 400;
            while (true)
            {
                hurry.WaitOne();
                timeBeginPeriod(1);
                Dictionary<IntPtr, long> told = null;
                for (var since = Stopwatch.StartNew(); since.ElapsedMilliseconds < Moment; Thread.Sleep(1))
                {
                    if (hurry.WaitOne(0)) since.Restart();
                    Dictionary<IntPtr, long> known = sizes;
                    if (known == told) continue;
                    foreach (KeyValuePair<IntPtr, long> one in known)
                    {
                        if (!IsOther(one.Key, one.Value)) continue;
                        told = known;
                        BeginInvoke((Action)LookNow);
                        break;
                    }
                }
                timeEndPeriod(1);
            }
        }

        /// Whatever happens shows in Windows' next picture, so once for each of them is enough. The
        /// host waits until it has the picture.
        void WaitForPictures()
        {
            while (true)
            {
                happened.WaitOne();
                // On the desktop for passwords there is nothing to wait for.
                if (DwmFlush() != 0) Thread.Sleep(15);
                BeginInvoke((Action)delegate
                {
                    // What happens from here on may be missing in the list.
                    isSoon = false;
                    if (hooks.Count > 0) Look();
                });
            }
        }

        /// The host wants something to happen to a window.
        public void Order(Message order)
        {
            const uint SystemCommand = 0x112, Close = 0xF060, MouseMove = 1;
            const int Maximize = 3, Minimize = 6, Restore = 9;
            Hurry();
            BeginInvoke((Action)delegate
            {
                var window = new IntPtr(order.Number("id"));
                switch (order.Text("do"))
                {
                    case "activate":
                        if (IsIconic(window)) ShowWindowAsync(window, Restore);
                        // Windows only lets a program do this that the user has touched last. A
                        // movement by nothing makes us that.
                        mouse_event(MouseMove, 0, 0, 0, IntPtr.Zero);
                        if (!SetForegroundWindow(window)) Log.Write("Windows does not activate the window");
                        break;
                    // None of these waits for the window's program, which may hang.
                    case "close": PostMessage(window, SystemCommand, new IntPtr(Close), IntPtr.Zero); break;
                    case "minimize": ShowWindowAsync(window, Minimize); break;
                    case "maximize": ShowWindowAsync(window, Maximize); break;
                    case "restore": ShowWindowAsync(window, Restore); break;
                    case "place":
                        int[] area = order.Numbers("area");
                        Rect seen, real;
                        if (area.Length != 4 || !GetWindowRect(window, out real)) break;
                        if (!Frame(window, out seen)) seen = real;
                        Place(window, seen, real, new Rect { Left = area[0], Top = area[1], Right = area[0] + area[2], Bottom = area[1] + area[3] });
                        break;
                }
            });
        }

        /// Moves what can be seen of a window to `wanted`. Its invisible edges come on top of that.
        static void Place(IntPtr window, Rect seen, Rect real, Rect wanted)
        {
            const uint NoOrder = 4, NoActivate = 0x10, Later = 0x4000;
            int left = wanted.Left - (seen.Left - real.Left), top = wanted.Top - (seen.Top - real.Top);
            int right = wanted.Right + (real.Right - seen.Right), bottom = wanted.Bottom + (real.Bottom - seen.Bottom);
            SetWindowPos(window, IntPtr.Zero, left, top, right - left, bottom - top, NoOrder | NoActivate | Later);
        }

        /// What can be seen of a window. Its real area has invisible edges that help the mouse.
        static bool Frame(IntPtr window, out Rect area)
        {
            const uint FrameBounds = 9;
            return DwmGetWindowAttribute(window, FrameBounds, out area, 16) == 0;
        }

        static IntPtr Taskbar
        {
            get { return FindWindow("Shell_TrayWnd", null); }
        }

        /// The taskbar would cover the lower ends of windows, and the host does not show it.
        void MakeRoom()
        {
            const uint GetWorkArea = 0x30, SetWorkArea = 0x2F, TellNobody = 0;
            Rect wanted = room.Value, now = new Rect();
            // Windows brings it back when the screen changes its size, for example.
            if (IsWindowVisible(Taskbar)) ShowWindow(Taskbar, 0);
            SystemParametersInfo(GetWorkArea, 0, ref now, 0);
            if (now.Equals(wanted))
            {
                // It has stayed like that for a moment.
                if (!later.Enabled && tries > 0)
                {
                    tries = 0;
                    FillRoom();
                }
                return;
            }
            // While Windows starts, the taskbar takes it back many times. If something never gives up,
            // this must not keep a processor busy.
            const int Enough = 10, Pause = 1000;
            later.Start();
            if (tries >= Enough && lastTry.ElapsedMilliseconds < Pause) return;
            if (++tries == Enough) Log.Write("something else wants the room of the windows");
            lastTry.Restart();
            // The taskbar would answer by setting its own idea of the room.
            SystemParametersInfo(SetWorkArea, 0, ref wanted, TellNobody);
        }

        /// Maximized windows have not heard of the new room, and still fill the old one.
        void FillRoom()
        {
            foreach (IntPtr window in Maximized())
            {
                Rect area, real;
                bool isKnown = Frame(window, out area) & GetWindowRect(window, out real);
                bool isInside = area.Top >= room.Value.Top && area.Bottom <= room.Value.Bottom;
                // Restoring and maximizing it again leaves some small, such as Edge.
                if (isKnown && !isInside) Place(window, area, real, room.Value);
            }
        }

        static List<IntPtr> Maximized()
        {
            var list = new List<IntPtr>();
            EnumWindows(delegate(IntPtr window, IntPtr more)
            {
                if (IsWindowVisible(window) && IsZoomed(window)) list.Add(window);
                return true;
            }, IntPtr.Zero);
            return list;
        }

        /// Whether windows fly to where they go when they are maximized, for example. The host has
        /// animations of its own, and both at once never fit together. Nothing of this is saved, so
        /// it is over when the user signs out at the latest.
        static void SetAnimations(bool isOn)
        {
            const uint SetAnimation = 0x49, TellNobody = 0;
            const string Key = @"HKEY_CURRENT_USER\Control Panel\Desktop\WindowMetrics";
            // What the user wants, unless they never said.
            bool isWanted = isOn && (Registry.GetValue(Key, "MinAnimate", null) as string) != "0";
            var how = new Animation { Size = Marshal.SizeOf(typeof(Animation)), Minimize = isWanted ? 1 : 0 };
            SystemParametersInfo(SetAnimation, (uint)how.Size, ref how, TellNobody);
        }

        /// As it is without us.
        public static void LeaveRoom()
        {
            SetAnimations(true);
            ShowTaskbar();
        }

        static void ShowTaskbar()
        {
            const uint SetWorkArea = 0x2F, TellEveryone = 2;
            IntPtr taskbar = Taskbar;
            if (taskbar == IntPtr.Zero) return;
            ShowWindow(taskbar, 8);
            Rect bar;
            var screen = Screen.PrimaryScreen.Bounds;
            var rest = new Rect { Left = screen.Left, Top = screen.Top, Right = screen.Right, Bottom = screen.Bottom };
            if (GetWindowRect(taskbar, out bar) && bar.Top > screen.Top) rest.Bottom = bar.Top;
            SystemParametersInfo(SetWorkArea, 0, ref rest, TellEveryone);
        }

        /// Whether the user sees something else than the desktop with the windows. The field for the
        /// password is on another one, and so are the questions for the administrator. The picture
        /// before that is not.
        bool IsCovered()
        {
            if (isLocked) return true;
            uint process;
            GetWindowThreadProcessId(GetForegroundWindow(), out process);
            if (process != 0 && ProgramOf(process).EndsWith("\\LockApp.exe")) return true;
            const uint ReadObjects = 1;
            const int Name = 2;
            IntPtr desktop = OpenInputDesktop(0, false, ReadObjects);
            if (desktop == IntPtr.Zero) return true;
            var name = new StringBuilder(64);
            int needed;
            bool isKnown = GetUserObjectInformation(desktop, Name, name, name.Capacity * 2, out needed);
            CloseDesktop(desktop);
            return !isKnown || name.ToString() != "Default";
        }

        /// The window that the user moves right now, without changing its size.
        static IntPtr Moved()
        {
            const uint InMoveOrSize = 2;
            const int FirstSizeCursor = 32642, LastSizeCursor = 32645;
            var state = new ThreadState { Size = Marshal.SizeOf(typeof(ThreadState)) };
            // 0 stands for the thread of the active window.
            if (!GetThreadState(0, ref state) || (state.Flags & InMoveOrSize) == 0) return IntPtr.Zero;
            // Windows says the same for both. Only the pointer looks different.
            var cursor = new CursorState { Size = Marshal.SizeOf(typeof(CursorState)) };
            if (!GetCursorState(ref cursor)) return IntPtr.Zero;
            for (int name = FirstSizeCursor; name <= LastSizeCursor; name++)
                if (cursor.Shape == LoadCursor(IntPtr.Zero, new IntPtr(name))) return IntPtr.Zero;
            return state.Moved;
        }

        void Look()
        {
            bool isCovered = IsCovered();
            moved = Moved();
            if (room.HasValue && !isCovered) MakeRoom();
            var all = new List<Message>();
            var alive = new HashSet<uint>();
            const int Enough = 500;
            // Something may have stopped it.
            if (leaving != IntPtr.Zero && (IsIconic(leaving) || left.ElapsedMilliseconds > Enough)) leaving = IntPtr.Zero;
            if (leaving != IntPtr.Zero) later.Start();
            var known = new Dictionary<IntPtr, long>();
            EnumWindows(delegate(IntPtr window, IntPtr more)
            {
                try
                {
                    Message entry = Describe(window, alive, known);
                    if (entry != null) all.Add(entry);
                }
                catch (Exception error) { Log.Write("window: " + error.Message); }
                return true;
            }, IntPtr.Zero);
            sizes = known;
            foreach (uint process in new List<uint>(programs.Keys))
                if (!alive.Contains(process)) programs.Remove(process);
            var message = new Message();
            message["message"] = "windows";
            message["windows"] = all;
            message["covered"] = isCovered;
            string text = Link.Json().Serialize(message);
            Link link = Link;
            if (text == last || link == null) return;
            last = text;
            news.Send(link, message);
        }

        /// Whether a window is where the user cannot get hold of it: above the room. Windows has it
        /// like that for a moment while somebody moves it.
        bool IsLost(IntPtr window, Rect area)
        {
            const int Style = -16, LeftButton = 1;
            const long Caption = 0xC00000;
            if (area.Top >= room.Value.Top || IsZoomed(window) || GetAsyncKeyState(LeftButton) < 0) return false;
            // Without a title, it is a menu, or it fills the whole screen on purpose.
            return (GetWindowLongPtr(window, Style).ToInt64() & Caption) == Caption;
        }

        static void MoveDown(IntPtr window, Rect real, int distance)
        {
            const uint NoSize = 1, NoOrder = 4, NoActivate = 0x10, Later = 0x4000;
            SetWindowPos(window, IntPtr.Zero, real.Left, real.Top + distance, 0, 0, NoSize | NoOrder | NoActivate | Later);
        }

        /// Nothing for what the user cannot see, and for the desktop itself.
        Message Describe(IntPtr window, HashSet<uint> alive, Dictionary<IntPtr, long> known)
        {
            const uint Cloaked = 14, BorderThickness = 37, Owner = 4;
            const string Menu = "#32768";
            const int Style = -16, MoreStyle = -20;
            const long Caption = 0xC00000, SizeFrame = 0x40000, ToolWindow = 0x80, Transparent = 0x20, NoActivate = 0x8000000;
            if (!IsWindowVisible(window)) return null;
            uint cloaked;
            // Windows of other desktops, and Store apps that wait in the background.
            if (DwmGetWindowAttribute(window, Cloaked, out cloaked, 4) == 0 && cloaked != 0) return null;
            var text = new StringBuilder(256);
            GetClassName(window, text, text.Capacity);
            string kind = text.ToString();
            switch (kind)
            {
                case "Progman":
                case "WorkerW":
                case "Shell_TrayWnd":
                case "Shell_SecondaryTrayWnd":
                    return null;
                // Windows draws the bar for the edges of the screen into one of these while the user
                // moves a window, and the list of Alt+Tab. They are much larger than what is in them,
                // so the rest would show the desktop on top of the Mac's windows.
                case "XamlExplorerHostIslandWindow":
                    if (room.HasValue) return null;
                    break;
            }
            bool isMinimized = IsIconic(window) || window == leaving;
            Rect area, real;
            GetWindowRect(window, out real);
            known[window] = SizeOf(real);
            if (!Frame(window, out area)) area = real;
            bool isPopup = room.HasValue && kind == Popups.Kind;
            if (isPopup)
            {
                int[] edges = popups.Edges(window);
                if (edges == null)
                {
                    // Until then it would show what is around it.
                    later.Start();
                    return null;
                }
                area = new Rect { Left = real.Left + edges[0], Top = real.Top + edges[1], Right = real.Right - edges[2], Bottom = real.Bottom - edges[3] };
            }
            if (!isMinimized && room.HasValue && IsLost(window, area)) MoveDown(window, real, room.Value.Top - area.Top);
            // The edges of a maximized window are outside of the room. Only at the edges of the
            // screen does Windows know that nobody sees them.
            if (!isMinimized && room.HasValue && IsZoomed(window))
                area = new Rect
                {
                    Left = Math.Max(area.Left, room.Value.Left),
                    Top = Math.Max(area.Top, room.Value.Top),
                    Right = Math.Min(area.Right, room.Value.Right),
                    Bottom = Math.Min(area.Bottom, room.Value.Bottom),
                };
            if (!isMinimized && (area.Right <= area.Left || area.Bottom <= area.Top)) return null;
            long style = GetWindowLongPtr(window, Style).ToInt64();
            long moreStyle = GetWindowLongPtr(window, MoreStyle).ToInt64();
            text = new StringBuilder(512);
            GetWindowText(window, text, text.Capacity);
            uint process;
            GetWindowThreadProcessId(window, out process);
            alive.Add(process);
            var entry = new Message();
            entry["id"] = window.ToInt64();
            entry["owner"] = GetWindow(window, Owner).ToInt64();
            entry["title"] = text.ToString();
            entry["class"] = kind;
            entry["program"] = ProgramOf(process);
            entry["area"] = new[] { area.Left, area.Top, area.Right - area.Left, area.Bottom - area.Top };
            // Windows draws this line over whatever is behind the window, so it is not all its own.
            uint border;
            bool hasBorder = !IsZoomed(window) && ((style & (Caption | SizeFrame)) != 0 || kind == Menu);
            entry["border"] = isPopup ? (int)Math.Round(GetDpiForWindow(window) / 96.0)
                : hasBorder && DwmGetWindowAttribute(window, BorderThickness, out border, 4) == 0 ? (int)border : 0;
            entry["edges"] = new[] { area.Left - real.Left, area.Top - real.Top, real.Right - area.Right, real.Bottom - area.Bottom };
            entry["minimized"] = isMinimized;
            entry["maximized"] = IsZoomed(window);
            entry["active"] = window == GetForegroundWindow();
            entry["moving"] = window == moved;
            // Menus, tooltips and the like come and go with another window.
            entry["popup"] = (style & Caption) != Caption && (style & SizeFrame) == 0
                || (moreStyle & (ToolWindow | NoActivate)) != 0;
            entry["through"] = (moreStyle & Transparent) != 0;
            return entry;
        }

        string ProgramOf(uint id)
        {
            const uint QueryLimited = 0x1000;
            string known;
            if (programs.TryGetValue(id, out known)) return known;
            IntPtr process = OpenProcess(QueryLimited, false, id);
            var name = new StringBuilder(1024);
            uint length = (uint)name.Capacity;
            // Programs of the administrator do not tell everybody.
            if (process == IntPtr.Zero || !QueryFullProcessImageName(process, 0, name, ref length)) name.Length = 0;
            if (process != IntPtr.Zero) CloseHandle(process);
            return programs[id] = name.ToString();
        }
    }
}
