namespace Perpendiculars
{
    using System;
    using System.Collections.Concurrent;
    using System.Collections.Generic;
    using System.Diagnostics;
    using System.Runtime.InteropServices;
    using System.Threading;

    /// Finds out what can be seen of the menus and tooltips of modern programs. Their windows are
    /// larger than that, for a shadow that they draw themselves, and only the description for screen
    /// readers says by how much. The programs answer slowly at times, so a thread of its own asks.
    sealed class Popups
    {
        public const string Kind = "Microsoft.UI.Content.PopupWindowSiteBridge";
        /// Longer than any of them needs, but not so long that a menu would seem broken.
        const int Patience = 200;

        [StructLayout(LayoutKind.Sequential)]
        public struct Rect
        {
            public int Left, Top, Right, Bottom;
        }

        [DllImport("user32.dll")]
        static extern bool GetWindowRect(IntPtr window, out Rect area);
        [DllImport("user32.dll")]
        static extern bool IsWindow(IntPtr window);
        [DllImport("user32.dll")]
        static extern uint GetDpiForWindow(IntPtr window);

        // From uiautomationclient.h. What is not used only keeps the places of the others.
        [ComImport, Guid("ff48dba4-60ef-4201-aa87-54103eef594e")]
        class Automation { }

        [ComImport, Guid("30cbe57d-d9d0-452a-ab13-7ac5ac4825ee"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        interface IAutomation
        {
            void At3(); void At4(); void At5();
            [PreserveSig] int ElementFromHandle(IntPtr window, out IElement element);
            void At7(); void At8(); void At9(); void At10(); void At11(); void At12(); void At13(); void At14(); void At15();
            [PreserveSig] int RawViewWalker(out IWalker walker);
        }

        [ComImport, Guid("4042c624-389c-4afc-a630-9df854a541fc"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        interface IWalker
        {
            void At3();
            [PreserveSig] int FirstChild(IElement element, out IElement child);
        }

        [ComImport, Guid("d22108aa-8ac5-49a5-837b-37bbb3d7591e"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        interface IElement
        {
            void At3(); void At4(); void At5(); void At6(); void At7(); void At8(); void At9(); void At10(); void At11();
            void At12(); void At13(); void At14(); void At15(); void At16(); void At17(); void At18(); void At19(); void At20();
            void At21(); void At22(); void At23(); void At24(); void At25(); void At26(); void At27(); void At28(); void At29();
            void At30(); void At31(); void At32(); void At33(); void At34(); void At35(); void At36(); void At37(); void At38();
            void At39(); void At40(); void At41(); void At42();
            [PreserveSig] int BoundingRectangle(out Rect area);
        }

        sealed class Known
        {
            public readonly Stopwatch Since = Stopwatch.StartNew();
            public uint Density;
            /// How much of the window is not to be seen: left, top, right and bottom.
            public volatile int[] Edges;
        }

        static readonly int[] None = { 0, 0, 0, 0 };
        readonly Dictionary<IntPtr, Known> all = new Dictionary<IntPtr, Known>();
        readonly BlockingCollection<KeyValuePair<IntPtr, Known>> questions = new BlockingCollection<KeyValuePair<IntPtr, Known>>();
        readonly Action answered;
        bool isRunning;

        /// `answered` is called on another thread.
        public Popups(Action answered)
        {
            this.answered = answered;
        }

        /// Gets ready, so that the first menu is as fast as the others.
        public void Start()
        {
            if (isRunning) return;
            isRunning = true;
            var thread = new Thread(Answer) { IsBackground = true, Name = "popups" };
            thread.SetApartmentState(ApartmentState.MTA);
            thread.Start();
        }

        /// How much of a window is not to be seen, or nothing if that is not known yet. A program uses
        /// the same window again for the same menu, so this only takes time once.
        public int[] Edges(IntPtr window)
        {
            uint density = GetDpiForWindow(window);
            Known known;
            if (!all.TryGetValue(window, out known) || known.Density != density)
            {
                foreach (IntPtr old in new List<IntPtr>(all.Keys))
                    if (!IsWindow(old)) all.Remove(old);
                all[window] = known = new Known { Density = density };
                questions.Add(new KeyValuePair<IntPtr, Known>(window, known));
            }
            return known.Edges ?? (known.Since.ElapsedMilliseconds < Patience ? null : None);
        }

        void Answer()
        {
            IWalker walker = null;
            IAutomation automation = null;
            try
            {
                automation = (IAutomation)new Automation();
                if (automation.RawViewWalker(out walker) < 0) walker = null;
            }
            catch (Exception error) { Log.Write("popups: " + error.Message); }
            foreach (var question in questions.GetConsumingEnumerable())
            {
                int[] edges = null;
                // Its contents may only be on their way.
                while (walker != null && question.Value.Since.ElapsedMilliseconds < Patience)
                {
                    try { edges = Ask(automation, walker, question.Key); }
                    catch (Exception error) { Log.Write("popup: " + error.Message); break; }
                    if (edges != null) break;
                    Thread.Sleep(5);
                }
                question.Value.Edges = edges ?? None;
                answered();
            }
        }

        /// The first thing inside with a place of its own is the menu or the tooltip.
        static int[] Ask(IAutomation automation, IWalker walker, IntPtr window)
        {
            const int Deepest = 5, Largest = 200;
            IElement element;
            Rect all;
            if (automation.ElementFromHandle(window, out element) < 0 || element == null) return null;
            if (!GetWindowRect(window, out all)) return null;
            for (int depth = 0; depth < Deepest; depth++)
            {
                IElement child;
                if (walker.FirstChild(element, out child) < 0 || child == null) return null;
                element = child;
                Rect part;
                if (element.BoundingRectangle(out part) < 0) return null;
                var edges = new[] { part.Left - all.Left, part.Top - all.Top, all.Right - part.Right, all.Bottom - part.Bottom };
                bool isInside = part.Right > part.Left && part.Bottom > part.Top;
                foreach (int edge in edges) isInside &= edge >= 0 && edge <= Largest;
                if (isInside) return edges;
            }
            return null;
        }
    }
}
