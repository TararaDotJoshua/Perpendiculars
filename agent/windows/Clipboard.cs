namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.Drawing;
    using System.Drawing.Imaging;
    using System.IO;
    using System.Runtime.InteropServices;
    using System.Runtime.InteropServices.ComTypes;
    using System.Text;
    using System.Threading;
    using System.Windows.Forms;
    using IComDataObject = System.Runtime.InteropServices.ComTypes.IDataObject;

    /// What Windows calls the kinds of content.
    static class Format
    {
        public const short UnicodeText = 13;
        public const short Dib = 8;
        public const short Files = 15;
        public static readonly short Html = Register("HTML Format");
        public static readonly short Rtf = Register("Rich Text Format");
        public static readonly short Png = Register("PNG");
        public static readonly short FileList = Register("FileGroupDescriptorW");
        public static readonly short FileContent = Register("FileContents");
        public static readonly short DropEffect = Register("Preferred DropEffect");
        /// Keeps the content out of the clipboard's history, and out of Microsoft's cloud.
        public static readonly short NotForMonitors = Register("ExcludeClipboardContentFromMonitorProcessing");
        public static readonly short Ignore = Register("Clipboard Viewer Ignore");

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        static extern uint RegisterClipboardFormat(string name);
        static short Register(string name)
        {
            return unchecked((short)RegisterClipboardFormat(name));
        }
    }

    /// What is on Windows' clipboard. Nobody can change it until this is disposed of.
    sealed class Opened : IDisposable
    {
        [DllImport("user32.dll")]
        static extern bool OpenClipboard(IntPtr window);
        [DllImport("user32.dll")]
        static extern bool CloseClipboard();
        [DllImport("user32.dll")]
        static extern bool IsClipboardFormatAvailable(uint format);
        [DllImport("user32.dll")]
        static extern IntPtr GetClipboardData(uint format);
        [DllImport("user32.dll")]
        static extern uint GetClipboardSequenceNumber();
        [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
        static extern uint DragQueryFile(IntPtr files, uint index, StringBuilder name, uint length);

        Opened() { }

        /// Nothing if another program has it for too long.
        public static Opened Try(IntPtr window)
        {
            for (int attempt = 0; attempt < 20; attempt++)
            {
                if (OpenClipboard(window)) return new Opened();
                Thread.Sleep(5);
            }
            return null;
        }

        public void Dispose()
        {
            CloseClipboard();
        }

        /// Goes up with every change, and also when a program delivers what it has only promised.
        public uint Count
        {
            get { return GetClipboardSequenceNumber(); }
        }

        public bool Has(short format)
        {
            return IsClipboardFormatAvailable(unchecked((ushort)format));
        }

        /// Password managers ask for that.
        public bool IsSecret
        {
            get { return Has(Format.NotForMonitors) || Has(Format.Ignore); }
        }

        IntPtr Handle(short format)
        {
            IntPtr data = GetClipboardData(unchecked((ushort)format));
            if (data == IntPtr.Zero) throw new IOException("the program does not deliver it");
            return data;
        }

        public byte[] Get(short format)
        {
            return Memory.Read(Handle(format));
        }

        public List<string> Files()
        {
            var paths = new List<string>();
            IntPtr files = Handle(Format.Files);
            uint count = DragQueryFile(files, uint.MaxValue, null, 0);
            for (uint i = 0; i < count; i++)
            {
                var name = new StringBuilder((int)DragQueryFile(files, i, null, 0) + 1);
                DragQueryFile(files, i, name, (uint)name.Capacity);
                paths.Add(name.ToString());
            }
            return paths;
        }
    }

    /// The shared clipboard. Its window belongs to the main thread, and so does Windows' clipboard.
    sealed class Clipboard : Control
    {
        const int WM_CLIPBOARDUPDATE = 0x31D;

        [DllImport("user32.dll")]
        static extern bool AddClipboardFormatListener(IntPtr window);
        [DllImport("ole32.dll")]
        static extern int OleSetClipboard(IComDataObject data);
        [DllImport("ole32.dll")]
        static extern int OleIsCurrentClipboard(IComDataObject data);

        /// The connection for messages, if there is one.
        public volatile Link Link;
        /// What the host has put on the clipboard.
        Offered offered;
        /// What the host should hear next.
        Message news;
        readonly object turn = new object();
        /// Counts what the user has copied here.
        long newest;
        /// Windows' count when the clipboard had the newest that we know of.
        uint seen;
        /// Programs copy in several steps, and fail if they find the clipboard open in between. So
        /// nobody looks before it has been quiet for a moment.
        readonly System.Windows.Forms.Timer quiet = new System.Windows.Forms.Timer { Interval = 80 };
        /// The files that the user has copied here, and for which offer.
        volatile Copied copied;

        public Clipboard()
        {
            CreateHandle();
            if (!AddClipboardFormatListener(Handle)) Log.Write("cannot watch the clipboard");
            quiet.Tick += delegate { Look(); };
        }

        protected override void WndProc(ref System.Windows.Forms.Message message)
        {
            if (message.Msg == WM_CLIPBOARDUPDATE) Wait();
            base.WndProc(ref message);
        }

        void Wait()
        {
            quiet.Stop();
            quiet.Start();
        }

        void Look()
        {
            quiet.Stop();
            try
            {
                if (offered != null && OleIsCurrentClipboard(offered) == 0) return;
                using (Opened opened = Opened.Try(Handle))
                {
                    // Whoever has it may only be reading, so nobody would tell us to look again.
                    if (opened == null) Wait();
                    else if (opened.Count != seen) Changed(opened);
                }
            }
            catch (Exception error) { Log.Write("clipboard: " + error.Message); }
        }

        /// Tells the host what there is.
        void Changed(Opened opened)
        {
            seen = opened.Count;
            offered = null;
            long offer = ++newest;
            Link link = Link;
            if (link == null) return;
            var kinds = new List<string>();
            int files = 0;
            bool isSecret = opened.IsSecret;
            if (!isSecret && opened.Has(Format.Files))
            {
                List<string> paths = opened.Files();
                copied = new Copied(offer, paths);
                files = paths.Count;
                if (files > 0) kinds.Add("files");
            }
            else if (!isSecret)
            {
                if (opened.Has(Format.UnicodeText)) kinds.Add("text");
                if (opened.Has(Format.Html)) kinds.Add("html");
                if (opened.Has(Format.Rtf)) kinds.Add("rtf");
                if (opened.Has(Format.Png) || opened.Has(Format.Dib)) kinds.Add("png");
            }
            // It may have been delivered because of us.
            seen = opened.Count;
            var message = new Message();
            message["message"] = "clipboard";
            message["offer"] = offer;
            message["kinds"] = kinds;
            message["files"] = files;
            // Not here, because a slow host would hold up every program that uses the clipboard.
            news = message;
            ThreadPool.QueueUserWorkItem(delegate
            {
                // Programs often copy in several steps. Only the last one counts, so it must be the
                // last that the host hears about.
                lock (turn)
                {
                    Message last = Interlocked.Exchange(ref news, null);
                    try { if (last != null) link.Send(last); }
                    catch (Exception) { }
                }
            });
        }

        /// The host has something new, or nothing any more.
        public void HostHas(Message offer)
        {
            BeginInvoke((Action)delegate
            {
                Offered next = null;
                if (offer.List("kinds").Count > 0) next = new Offered(offer);
                else if (offered == null || OleIsCurrentClipboard(offered) != 0) return;
                int result = 0;
                for (int attempt = 0; attempt < 20; attempt++)
                {
                    // Other programs have it open now and then.
                    offered = next;
                    result = OleSetClipboard(next);
                    if (result == 0) return;
                    Thread.Sleep(25);
                }
                offered = null;
                Log.Write("cannot use the clipboard: 0x" + result.ToString("x"));
            });
        }

        /// Somebody pastes on the host.
        public void HostWants(Message request)
        {
            var worker = new Thread(() =>
            {
                try { Bring(request); }
                catch (Exception error) { Log.Write("cannot send the clipboard: " + error.Message); }
            });
            worker.IsBackground = true;
            worker.Start();
        }

        void Bring(Message request)
        {
            var ticket = new Message();
            ticket["ticket"] = request.Number("ticket");
            using (Link link = Host.Open("bring", ticket))
            {
                Stream content = null;
                try
                {
                    long offer = request.Number("offer");
                    string kind = request.Text("kind");
                    if (kind == "files")
                    {
                        Copied files = copied;
                        if (files != null && files.Offer == offer)
                            content = request.Has("file") ? files.Open((int)request.Number("file")) : files.List();
                    }
                    else
                    {
                        byte[] data = (byte[])Invoke((Func<byte[]>)(() => Read(kind)));
                        if (data != null) content = new MemoryStream(data);
                    }
                }
                catch (Exception error) { Log.Write("cannot read " + request.Text("kind") + ": " + error.Message); }
                if (content == null) Log.Write("nothing to send for offer " + request.Number("offer") + " of " + newest);
                if (content == null) Outgoing.Fail(link);
                else using (content) Outgoing.Send(link, content);
            }
        }

        byte[] Read(string kind)
        {
            // That is the host's own, which only it can deliver.
            if (offered != null && OleIsCurrentClipboard(offered) == 0) return null;
            using (Opened opened = Opened.Try(Handle))
            {
                if (opened == null) throw new IOException("another program keeps the clipboard");
                // If there is something newer already, that is what the user wants. But Windows also
                // counts a change when a program only delivers what it has promised.
                if (opened.IsSecret) return null;
                try
                {
                    switch (kind)
                    {
                        case "text":
                            string text = Encoding.Unicode.GetString(opened.Get(Format.UnicodeText));
                            int end = text.IndexOf('\0');
                            if (end >= 0) text = text.Substring(0, end);
                            return Encoding.UTF8.GetBytes(text.Replace("\r\n", "\n"));
                        case "html":
                            return Html.Fragment(opened.Get(Format.Html));
                        case "rtf":
                            byte[] rtf = opened.Get(Format.Rtf);
                            int length = Array.IndexOf(rtf, (byte)0);
                            if (length >= 0) Array.Resize(ref rtf, length);
                            return rtf;
                        case "png":
                            return opened.Has(Format.Png) ? opened.Get(Format.Png) : Picture.Png(opened.Get(Format.Dib));
                    }
                    return null;
                }
                finally { seen = opened.Count; }
            }
        }
    }

    static class Memory
    {
        [DllImport("kernel32.dll")]
        static extern IntPtr GlobalAlloc(uint flags, UIntPtr size);
        [DllImport("kernel32.dll")]
        static extern IntPtr GlobalLock(IntPtr memory);
        [DllImport("kernel32.dll")]
        static extern bool GlobalUnlock(IntPtr memory);
        [DllImport("kernel32.dll")]
        static extern UIntPtr GlobalSize(IntPtr memory);
        [DllImport("ole32.dll")]
        public static extern void ReleaseStgMedium(ref STGMEDIUM medium);

        public static byte[] Read(IntPtr memory)
        {
            var data = new byte[(int)GlobalSize(memory)];
            IntPtr start = GlobalLock(memory);
            if (start == IntPtr.Zero) throw new IOException("the content is not in memory");
            try { Marshal.Copy(start, data, 0, data.Length); }
            finally { GlobalUnlock(memory); }
            return data;
        }

        /// Memory that whoever pastes will free.
        public static IntPtr Make(byte[] data)
        {
            const uint Movable = 2;
            IntPtr memory = GlobalAlloc(Movable, new UIntPtr((uint)Math.Max(data.Length, 1)));
            if (memory == IntPtr.Zero) throw new OutOfMemoryException();
            IntPtr start = GlobalLock(memory);
            Marshal.Copy(data, 0, start, data.Length);
            GlobalUnlock(memory);
            return memory;
        }
    }

    /// Windows wraps parts of pages in a text that says where they start and end, in bytes.
    static class Html
    {
        const string Before = "<html><body>\r\n<!--StartFragment-->";
        const string After = "<!--EndFragment-->\r\n</body></html>";
        const string Header =
            "Version:0.9\r\nStartHTML:{0:d10}\r\nEndHTML:{1:d10}\r\nStartFragment:{2:d10}\r\nEndFragment:{3:d10}\r\n";

        public static byte[] Fragment(byte[] data)
        {
            string header = Encoding.ASCII.GetString(data, 0, Math.Min(data.Length, 1000));
            int start = Position(header, "StartFragment:");
            int end = Position(header, "EndFragment:");
            if (start < 0 || end < start || end > data.Length) throw new IOException("the page is damaged");
            var fragment = new byte[end - start];
            Buffer.BlockCopy(data, start, fragment, 0, fragment.Length);
            return fragment;
        }

        static int Position(string header, string name)
        {
            int start = header.IndexOf(name, StringComparison.OrdinalIgnoreCase);
            if (start < 0) return -1;
            start += name.Length;
            int end = start;
            while (end < header.Length && char.IsDigit(header[end])) end++;
            int position;
            return int.TryParse(header.Substring(start, end - start), out position) ? position : -1;
        }

        public static byte[] Wrap(string page)
        {
            // Only what is visible of a whole page.
            int body = page.IndexOf("<body", StringComparison.OrdinalIgnoreCase);
            if (body >= 0) body = page.IndexOf('>', body);
            if (body >= 0)
            {
                int end = page.LastIndexOf("</body", StringComparison.OrdinalIgnoreCase);
                page = end > body ? page.Substring(body + 1, end - body - 1) : page.Substring(body + 1);
            }
            int header = string.Format(Header, 0, 0, 0, 0).Length;
            int length = Encoding.UTF8.GetByteCount(page);
            int start = header + Before.Length;
            string all = string.Format(Header, header, start + length + After.Length, start, start + length)
                + Before + page + After + "\0";
            return Encoding.UTF8.GetBytes(all);
        }
    }

    static class Picture
    {
        /// Windows' own kind of picture is what is in a BMP file, without the first 14 bytes.
        public static byte[] Png(byte[] dib)
        {
            const int FileHeader = 14, OldHeader = 40, Bitfields = 3;
            int header = BitConverter.ToInt32(dib, 0);
            int bits = BitConverter.ToInt16(dib, 14);
            int colors = BitConverter.ToInt32(dib, 32);
            if (colors == 0 && bits <= 8) colors = 1 << bits;
            int masks = header == OldHeader && BitConverter.ToInt32(dib, 16) == Bitfields ? 12 : 0;
            var file = new byte[FileHeader + dib.Length];
            file[0] = (byte)'B';
            file[1] = (byte)'M';
            BitConverter.GetBytes(file.Length).CopyTo(file, 2);
            BitConverter.GetBytes(FileHeader + header + masks + 4 * colors).CopyTo(file, 10);
            dib.CopyTo(file, FileHeader);
            using (var image = new Bitmap(new MemoryStream(file)))
            {
                var png = new MemoryStream();
                image.Save(png, ImageFormat.Png);
                return png.ToArray();
            }
        }

        /// For programs that do not know PNG, which is most of them.
        public static byte[] Dib(byte[] png)
        {
            using (var image = new Bitmap(new MemoryStream(png)))
            using (var flat = new Bitmap(image.Width, image.Height, PixelFormat.Format32bppRgb))
            {
                using (Graphics canvas = Graphics.FromImage(flat))
                {
                    // Such pictures have no transparency.
                    canvas.Clear(Color.White);
                    canvas.DrawImage(image, 0, 0, image.Width, image.Height);
                }
                const int Header = 40;
                int stride = flat.Width * 4;
                var dib = new byte[Header + stride * flat.Height];
                BitConverter.GetBytes(Header).CopyTo(dib, 0);
                BitConverter.GetBytes(flat.Width).CopyTo(dib, 4);
                BitConverter.GetBytes(flat.Height).CopyTo(dib, 8);
                dib[12] = 1;
                dib[14] = 32;
                BitConverter.GetBytes(stride * flat.Height).CopyTo(dib, 20);
                BitmapData pixels = flat.LockBits(
                    new Rectangle(0, 0, flat.Width, flat.Height), ImageLockMode.ReadOnly, PixelFormat.Format32bppRgb);
                for (int y = 0; y < flat.Height; y++)
                    // The last line comes first.
                    Marshal.Copy(pixels.Scan0 + (flat.Height - 1 - y) * pixels.Stride, dib, Header + y * stride, stride);
                flat.UnlockBits(pixels);
                return dib;
            }
        }
    }
}
