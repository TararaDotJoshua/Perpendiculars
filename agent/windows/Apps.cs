namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.ComponentModel;
    using System.Diagnostics;
    using System.IO;
    using System.Runtime.InteropServices;
    using System.Security.Cryptography;
    using System.Text;
    using System.Threading;

    /// The programs that the user can start: what "All apps" in the Start menu shows. The host starts
    /// them by their names there.
    sealed class Apps
    {
        const string Folder = "shell:AppsFolder";

        [StructLayout(LayoutKind.Sequential)]
        struct Size
        {
            public int Width, Height;
        }

        [ComImport, Guid("43826d1e-e718-42ee-bc55-a1e261c37bfe"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        interface IShellItem
        {
            void BindToHandler(IntPtr context, [In] ref Guid handler, [In] ref Guid kind, [MarshalAs(UnmanagedType.Interface)] out object result);
            void GetParent(out IShellItem parent);
            [PreserveSig]
            int GetDisplayName(uint kind, [MarshalAs(UnmanagedType.LPWStr)] out string name);
            void GetAttributes(uint mask, out uint attributes);
            void Compare(IShellItem other, uint how, out int order);
        }

        [ComImport, Guid("70629033-e363-4a28-a567-0db78006e6d7"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        interface IEnumShellItems
        {
            [PreserveSig]
            int Next(uint count, out IShellItem item, out uint fetched);
            void Skip(uint count);
            void Reset();
            void Clone(out IEnumShellItems other);
        }

        [ComImport, Guid("bcc18b79-ba16-442f-80c4-8a59c30c463b"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
        interface IShellItemImageFactory
        {
            [PreserveSig]
            int GetImage(Size size, uint how, out IntPtr bitmap);
        }

        [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
        static extern void SHCreateItemFromParsingName(string name, IntPtr context, [In] ref Guid kind, [MarshalAs(UnmanagedType.Interface)] out IShellItem item);
        [DllImport("user32.dll")]
        static extern bool AllowSetForegroundWindow(int process);
        [DllImport("mpr.dll", CharSet = CharSet.Unicode)]
        static extern int WNetGetConnection(string local, StringBuilder remote, ref int length);
        [DllImport("user32.dll")]
        static extern void mouse_event(uint what, int x, int y, uint data, IntPtr extra);

        struct App
        {
            public string Id, Name;
            public IShellItem Item;
        }

        /// The connection for messages, if there is one.
        Link link;
        readonly Timer soon;
        readonly List<FileSystemWatcher> watchers = new List<FileSystemWatcher>();

        public Apps()
        {
            soon = new Timer(delegate { InShell(Tell); });
            // Where installers put what the Start menu shows, and where Store apps keep their data.
            Watch(Environment.SpecialFolder.CommonPrograms, "", true);
            Watch(Environment.SpecialFolder.Programs, "", true);
            Watch(Environment.SpecialFolder.LocalApplicationData, "Packages", false);
        }

        public Link Link
        {
            set
            {
                Volatile.Write(ref link, value);
                // Signing in is busy enough without this.
                if (value != null) soon.Change(15000, Timeout.Infinite);
            }
        }

        void Watch(Environment.SpecialFolder place, string folder, bool isDeep)
        {
            try
            {
                var watcher = new FileSystemWatcher(Path.Combine(Environment.GetFolderPath(place), folder))
                {
                    IncludeSubdirectories = isDeep,
                    NotifyFilter = NotifyFilters.FileName | NotifyFilters.DirectoryName,
                };
                // Installers do many things, one after the other.
                FileSystemEventHandler changed = delegate { soon.Change(5000, Timeout.Infinite); };
                watcher.Created += changed;
                watcher.Deleted += changed;
                watcher.Renamed += delegate { soon.Change(5000, Timeout.Infinite); };
                watcher.EnableRaisingEvents = true;
                watchers.Add(watcher);
            }
            catch (Exception error)
            {
                if (!(error is ArgumentException || error is IOException)) throw;
                Log.Write("apps: " + error.Message);
            }
        }

        /// The shell wants a thread of its own kind.
        static void InShell(ThreadStart work)
        {
            var thread = new Thread(delegate()
            {
                try { work(); }
                catch (Exception error) { Log.Write("apps: " + error.Message); }
            });
            thread.SetApartmentState(ApartmentState.STA);
            thread.IsBackground = true;
            thread.Priority = ThreadPriority.BelowNormal;
            thread.Start();
        }

        /// Lets the host know which list there is. It asks for it if it has another one.
        void Tell()
        {
            Link host = Volatile.Read(ref link);
            if (host == null) return;
            var all = new StringBuilder(Host.Build);
            foreach (App app in All()) all.Append('\n').Append(app.Id).Append('\t').Append(app.Name);
            var message = new Message();
            message["message"] = "apps";
            using (var hash = SHA256.Create())
                message["fingerprint"] = BitConverter.ToString(hash.ComputeHash(Encoding.UTF8.GetBytes(all.ToString())), 0, 16).Replace("-", "");
            host.Send(message);
        }

        static IEnumerable<App> All()
        {
            const uint NormalName = 0, NameInFolder = 0x80018001;
            Guid item = typeof(IShellItem).GUID, items = typeof(IEnumShellItems).GUID;
            var handler = new Guid("94f60519-2850-4924-aa5a-d15e84868039");
            IShellItem folder, next;
            SHCreateItemFromParsingName(Folder, IntPtr.Zero, ref item, out folder);
            object list;
            folder.BindToHandler(IntPtr.Zero, ref handler, ref items, out list);
            uint fetched;
            while (((IEnumShellItems)list).Next(1, out next, out fetched) == 0 && fetched == 1)
            {
                var app = new App { Item = next };
                if (next.GetDisplayName(NameInFolder, out app.Id) != 0 || next.GetDisplayName(NormalName, out app.Name) != 0) continue;
                // Links to pages are there, too.
                if (app.Id.StartsWith("http:") || app.Id.StartsWith("https:")) continue;
                yield return app;
            }
        }

        /// Sends all of them. First the length of a list, then the list, and then their icons.
        public static void List(Message message)
        {
            InShell(delegate
            {
                using (Link link = Bring(message))
                {
                    var apps = new List<Message>();
                    var icons = new MemoryStream();
                    try
                    {
                        foreach (App app in All())
                        {
                            byte[] icon = Icon(app.Item);
                            if (icon != null) icons.Write(icon, 0, icon.Length);
                            var entry = new Message();
                            entry["id"] = app.Id;
                            entry["name"] = app.Name;
                            entry["icon"] = icon == null ? 0 : icon.Length;
                            apps.Add(entry);
                        }
                    }
                    catch
                    {
                        Outgoing.Fail(link);
                        throw;
                    }
                    byte[] list = Encoding.UTF8.GetBytes(Link.Json().Serialize(apps));
                    var all = new MemoryStream();
                    all.Write(BitConverter.GetBytes(list.Length), 0, 4);
                    all.Write(list, 0, list.Length);
                    icons.WriteTo(all);
                    all.Position = 0;
                    Outgoing.Send(link, all);
                }
            });
        }

        static Link Bring(Message message)
        {
            var bring = new Message();
            bring["ticket"] = message.Number("ticket");
            return Host.Open("bring", bring);
        }

        static byte[] Icon(IShellItem item)
        {
            const uint OnlyIcon = 4;
            IntPtr bitmap;
            var size = new Size { Width = 256, Height = 256 };
            if (((IShellItemImageFactory)item).GetImage(size, OnlyIcon, out bitmap) != 0) return null;
            try { return Pictures.Png(bitmap); }
            finally { Pictures.Release(bitmap); }
        }

        /// The same file on a drive with a letter, if there is one. Programs and people like that better.
        static string OnDrive(string file)
        {
            for (char letter = 'D'; letter <= 'Z'; letter++)
            {
                var place = new StringBuilder(1024);
                int length = place.Capacity;
                if (WNetGetConnection(letter + ":", place, ref length) != 0) continue;
                string start = place + "\\";
                if (file.StartsWith(start, StringComparison.OrdinalIgnoreCase)) return letter + ":\\" + file.Substring(start.Length);
            }
            return file;
        }

        /// Without a program, this is what a double click on the file does.
        static void Start(string app, string file)
        {
            const int NoProgram = 1155;
            if (app != null) Process.Start(Folder + "\\" + app, file == null ? "" : "\"" + file + "\"");
            else
                try { Process.Start(file); }
                catch (Win32Exception error)
                {
                    if (error.NativeErrorCode != NoProgram) throw;
                    // Lets the user choose one.
                    Process.Start(new ProcessStartInfo(file) { Verb = "openas" });
                }
        }

        /// Starts one, or files with it, and says whether that worked.
        public static void Open(Message message)
        {
            InShell(delegate
            {
                using (Link link = Bring(message))
                {
                    var answer = new Message();
                    answer["problem"] = null;
                    try
                    {
                        // Windows only puts it in front for a program that the user has touched last.
                        // A movement by nothing makes us that.
                        const uint MouseMove = 1;
                        const int AnyProcess = -1;
                        mouse_event(MouseMove, 0, 0, 0, IntPtr.Zero);
                        AllowSetForegroundWindow(AnyProcess);
                        string app = message.Text("app");
                        List<string> files = message.List("files");
                        foreach (string file in files) Start(app, OnDrive(file));
                        if (files.Count == 0) Start(app, null);
                    }
                    catch (Exception error) { answer["problem"] = error.Message; }
                    link.Send(answer);
                }
            });
        }
    }
}
