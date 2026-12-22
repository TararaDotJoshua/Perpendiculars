namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.Drawing;
    using System.Runtime.InteropServices;
    using System.Text;
    using System.Windows.Forms;
    using Microsoft.Win32;

    /// While somebody looks at the screen through the host, the host draws the pointer, so that it is
    /// never behind the hand. This has Windows not draw it, and tells what it looks like. Windows
    /// draws it again as soon as this program is gone, whatever the reason.
    sealed class Pointer : Control
    {
        const uint DesktopSwitch = 0x0020, Shown = 0x8002, Hidden = 0x8003, Renamed = 0x800C;
        const int PointerObject = -9;
        const int Arrow = 32512;
        const int LargestSide = 256;

        delegate void WinEvent(IntPtr hook, uint kind, IntPtr window, int part, int child, uint thread, uint time);

        [StructLayout(LayoutKind.Sequential)]
        struct CursorInfo
        {
            public int Size, Flags;
            public IntPtr Cursor;
            public int X, Y;
        }

        [StructLayout(LayoutKind.Sequential)]
        struct IconInfo
        {
            public int IsIcon, HotX, HotY;
            public IntPtr Mask, Colors;
        }

        [DllImport("user32.dll")]
        static extern IntPtr SetWinEventHook(uint first, uint last, IntPtr module, WinEvent call, uint process, uint thread, uint flags);
        [DllImport("user32.dll")]
        static extern bool UnhookWinEvent(IntPtr hook);
        [DllImport("user32.dll")]
        static extern bool GetCursorInfo(ref CursorInfo info);
        [DllImport("user32.dll", EntryPoint = "LoadCursorW")]
        static extern IntPtr LoadCursor(IntPtr module, IntPtr name);
        [DllImport("user32.dll")]
        static extern bool GetIconInfo(IntPtr icon, out IconInfo info);
        [DllImport("user32.dll")]
        static extern bool DrawIconEx(IntPtr canvas, int left, int top, IntPtr icon, int width, int height, int step, IntPtr brush, uint how);
        [DllImport("kernel32.dll")]
        static extern uint SetThreadExecutionState(uint state);
        [DllImport("Magnification.dll")]
        static extern bool MagInitialize();
        [DllImport("Magnification.dll")]
        static extern bool MagShowSystemCursor(bool isShown);

        /// The connection for messages, if there is one.
        public volatile Link Link;
        readonly Newest news = new Newest();
        readonly WinEvent call;
        readonly List<IntPtr> hooks = new List<IntPtr>();
        /// Some pointers move by themselves.
        readonly System.Windows.Forms.Timer motion = new System.Windows.Forms.Timer { Interval = 50 };
        IntPtr shown;
        int step;
        string last;

        public Pointer()
        {
            CreateHandle();
            // The garbage collector does not know that Windows still has it.
            call = delegate(IntPtr hook, uint kind, IntPtr window, int part, int child, uint thread, uint time)
            {
                if (kind == DesktopSwitch) MagShowSystemCursor(false);
                if (kind == DesktopSwitch || part == PointerObject) Look();
            };
            motion.Tick += delegate { step++; Tell(); };
            // Another size, or other colours.
            SystemEvents.DisplaySettingsChanged += delegate { BeginInvoke((Action)Look); };
            SystemEvents.UserPreferenceChanged += delegate { BeginInvoke((Action)Look); };
        }

        public void Watch(bool isWatched)
        {
            BeginInvoke((Action)delegate
            {
                // The user looks at the Mac's screen, which turns itself off.
                const uint Continuous = 0x80000000, NeedsDisplay = 2;
                SetThreadExecutionState(isWatched ? Continuous | NeedsDisplay : Continuous);
                foreach (IntPtr hook in hooks) UnhookWinEvent(hook);
                hooks.Clear();
                motion.Stop();
                last = null;
                shown = IntPtr.Zero;
                bool isDone = MagInitialize() && MagShowSystemCursor(!isWatched);
                if (!isDone) Log.Write("Windows keeps drawing the pointer");
                if (!isWatched || !isDone) return;
                foreach (uint[] range in new[] { new[] { DesktopSwitch, DesktopSwitch }, new[] { Shown, Hidden }, new[] { Renamed, Renamed } })
                    hooks.Add(SetWinEventHook(range[0], range[1], IntPtr.Zero, call, 0, 0, 0));
                Look();
            });
        }

        /// Finds out which pointer there is now.
        void Look()
        {
            const int IsShown = 1;
            if (hooks.Count == 0) return;
            var info = new CursorInfo { Size = Marshal.SizeOf(typeof(CursorInfo)) };
            // It does not tell while the screen is locked. After a touch there is none, but the host has
            // no touch screen.
            if (!GetCursorInfo(ref info) || (info.Flags & ~IsShown) != 0)
            {
                info.Cursor = LoadCursor(IntPtr.Zero, new IntPtr(Arrow));
                info.Flags = IsShown;
            }
            IntPtr cursor = info.Flags == IsShown ? info.Cursor : IntPtr.Zero;
            if (cursor != shown)
            {
                motion.Stop();
                step = 0;
                shown = cursor;
            }
            Tell();
            // What does not move looks the same with every number.
            if (cursor != IntPtr.Zero && !motion.Enabled && Phrase(Describe(cursor, 1)) != last) motion.Start();
        }

        static string Phrase(Message shape)
        {
            return shape == null ? "" : shape.Text("pixels");
        }

        void Tell()
        {
            Message shape = null;
            if (shown != IntPtr.Zero)
            {
                shape = Describe(shown, step);
                if (shape == null && step > 0) shape = Describe(shown, step = 0);
            }
            string text = Phrase(shape);
            Link link = Link;
            if (text == last || link == null) return;
            last = text;
            var message = new Message();
            message["message"] = "pointer";
            message["shape"] = shape;
            news.Send(link, message);
        }

        static Message Describe(IntPtr cursor, int step)
        {
            IconInfo info;
            if (!GetIconInfo(cursor, out info)) return null;
            Size size = Pictures.SizeOf(info.Mask);
            // Without colours, the mask has two halves.
            if (info.Colors == IntPtr.Zero) size.Height /= 2;
            Pictures.Release(info.Colors);
            Pictures.Release(info.Mask);
            if (size.Width < 1 || size.Height < 1) return null;
            double scale = Math.Min(1, (double)LargestSide / Math.Max(size.Width, size.Height));
            int width = Math.Max(1, (int)(size.Width * scale)), height = Math.Max(1, (int)(size.Height * scale));
            const uint Normal = 3;
            Predicate<IntPtr> draw = canvas => DrawIconEx(canvas, 0, 0, cursor, width, height, step, IntPtr.Zero, Normal);
            int[] onBlack = Pictures.Draw(width, height, 0, draw);
            // Fails if it has no such step.
            int[] onWhite = Pictures.Draw(width, height, 0xFFFFFF, draw);
            if (onBlack == null || onWhite == null) return null;
            var pixels = new StringBuilder(width * height * 8);
            foreach (uint pixel in Blend(onBlack, onWhite, width)) pixels.Append(pixel.ToString("x8"));
            var shape = new Message();
            shape["width"] = width;
            shape["height"] = height;
            shape["hot"] = new[] { Inside(info.HotX * scale, width), Inside(info.HotY * scale, height) };
            shape["pixels"] = pixels.ToString();
            return shape;
        }

        static int Inside(double at, int size)
        {
            return Math.Max(0, Math.Min(size - 1, (int)at));
        }

        /// Windows has several kinds of pointers. What they do to black and to white tells how opaque each
        /// pixel is, whatever the kind.
        static uint[] Blend(int[] onBlack, int[] onWhite, int width)
        {
            const uint Black = 0xFF000000, White = 0xFFFFFFFF;
            var pixels = new uint[onBlack.Length];
            var turned = new List<int>();
            for (int at = 0; at < pixels.Length; at++)
            {
                int most = 0, difference = 0;
                for (int shift = 0; shift < 24; shift += 8)
                {
                    int black = onBlack[at] >> shift & 255, white = onWhite[at] >> shift & 255;
                    most = Math.Max(most, black);
                    difference += white - black;
                }
                // It turns what is behind it into the opposite. The Mac has nothing like that.
                if (difference < 0) turned.Add(at);
                int opacity = Math.Max(most, Math.Min(255, 255 - difference / 3));
                if (opacity <= 0) continue;
                uint pixel = (uint)opacity << 24;
                for (int shift = 0; shift < 24; shift += 8)
                    pixel |= (uint)((onBlack[at] >> shift & 255) * 255 / opacity) << shift;
                pixels[at] = pixel;
            }
            // Black with a white border can be seen everywhere, too.
            foreach (int at in turned)
                for (int down = -1; down <= 1; down++)
                    for (int across = -1; across <= 1; across++)
                    {
                        int column = at % width + across, near = at + down * width + across;
                        if (column >= 0 && column < width && near >= 0 && near < pixels.Length && pixels[near] == 0) pixels[near] = White;
                    }
            foreach (int at in turned) pixels[at] = Black;
            return pixels;
        }
    }
}
