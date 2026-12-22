namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.IO;
    using System.Runtime.InteropServices;
    using System.Runtime.InteropServices.ComTypes;
    using System.Text;
    using IComDataObject = System.Runtime.InteropServices.ComTypes.IDataObject;

    /// Files and folders that the user has copied in Windows.
    sealed class Copied
    {
        const int MostEntries = 100000;

        public readonly long Offer;
        readonly List<string> paths;
        List<Message> entries;
        List<string> places;

        public Copied(long offer, List<string> paths)
        {
            Offer = offer;
            this.paths = paths;
        }

        /// The list with everything in the folders, too.
        public Stream List()
        {
            lock (this)
            {
                Collect();
                return new MemoryStream(Encoding.UTF8.GetBytes(Link.Json().Serialize(entries)));
            }
        }

        public Stream Open(int place)
        {
            lock (this)
            {
                Collect();
                return new FileStream(places[place], FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
            }
        }

        void Collect()
        {
            if (entries != null) return;
            entries = new List<Message>();
            places = new List<string>();
            foreach (string path in paths) Add(path, new List<string>());
        }

        void Add(string path, List<string> parents)
        {
            if (entries.Count >= MostEntries) throw new IOException("too many files");
            FileAttributes attributes = File.GetAttributes(path);
            bool isFolder = (attributes & FileAttributes.Directory) != 0;
            // Links could lead around in circles.
            if (isFolder && parents.Count > 0 && (attributes & FileAttributes.ReparsePoint) != 0) return;
            string name = Path.GetFileName(path.TrimEnd('\\'));
            // A drive has none.
            if (name == "") name = "Drive " + path[0];
            var way = new List<string>(parents);
            way.Add(name);
            var entry = new Message();
            entry["path"] = way;
            entry["size"] = isFolder ? (object)null : new FileInfo(path).Length;
            entries.Add(entry);
            places.Add(path);
            if (!isFolder) return;
            foreach (string child in Directory.GetFileSystemEntries(path)) Add(child, way);
        }
    }

    /// Something of the host's on the clipboard of Windows. The content arrives when it is pasted.
    sealed class Offered : IComDataObject
    {
        const int DV_E_FORMATETC = unchecked((int)0x80040064);
        const int E_NOTIMPL = unchecked((int)0x80004001);
        const int OLE_E_ADVISENOTSUPPORTED = unchecked((int)0x80040003);

        [DllImport("shell32.dll")]
        static extern int SHCreateStdEnumFmtEtc(uint count, FORMATETC[] formats, out IEnumFORMATETC list);

        readonly long offer;
        readonly List<FORMATETC> formats = new List<FORMATETC>();
        readonly Dictionary<string, byte[]> known = new Dictionary<string, byte[]>();

        public Offered(Message offer)
        {
            this.offer = offer.Number("offer");
            foreach (string kind in offer.List("kinds"))
                switch (kind)
                {
                    case "text": Add(Format.UnicodeText, TYMED.TYMED_HGLOBAL); break;
                    case "html": Add(Format.Html, TYMED.TYMED_HGLOBAL); break;
                    case "rtf": Add(Format.Rtf, TYMED.TYMED_HGLOBAL); break;
                    case "png":
                        Add(Format.Png, TYMED.TYMED_HGLOBAL);
                        Add(Format.Dib, TYMED.TYMED_HGLOBAL);
                        break;
                    case "files":
                        Add(Format.FileList, TYMED.TYMED_HGLOBAL);
                        Add(Format.FileContent, TYMED.TYMED_ISTREAM);
                        Add(Format.DropEffect, TYMED.TYMED_HGLOBAL);
                        break;
                }
            Add(Format.NotForMonitors, TYMED.TYMED_HGLOBAL);
        }

        void Add(short format, TYMED medium)
        {
            formats.Add(new FORMATETC
            {
                cfFormat = format,
                dwAspect = DVASPECT.DVASPECT_CONTENT,
                lindex = -1,
                tymed = medium,
            });
        }

        public void GetData(ref FORMATETC format, out STGMEDIUM medium)
        {
            medium = new STGMEDIUM();
            int result = QueryGetData(ref format);
            if (result != 0) Marshal.ThrowExceptionForHR(result);
            try
            {
                if (format.cfFormat == Format.FileContent)
                {
                    var stream = new RemoteFile(offer, Math.Max(format.lindex, 0), SizeOf(Math.Max(format.lindex, 0)));
                    medium.tymed = TYMED.TYMED_ISTREAM;
                    medium.unionmember = Marshal.GetComInterfaceForObject(stream, typeof(IStream));
                    return;
                }
                medium.unionmember = Memory.Make(Content(format.cfFormat));
                medium.tymed = TYMED.TYMED_HGLOBAL;
            }
            catch (Exception error)
            {
                Log.Write("cannot paste: " + (error is AggregateException ? error.InnerException : error).Message);
                Marshal.ThrowExceptionForHR(DV_E_FORMATETC);
            }
        }

        byte[] Content(short format)
        {
            if (format == Format.UnicodeText)
                return Encoding.Unicode.GetBytes(Encoding.UTF8.GetString(Get("text")).Replace("\n", "\r\n") + "\0");
            if (format == Format.Html) return Html.Wrap(Encoding.UTF8.GetString(Get("html")));
            if (format == Format.Rtf) return Get("rtf");
            if (format == Format.Png) return Get("png");
            if (format == Format.Dib) return Picture.Dib(Get("png"));
            if (format == Format.FileList) return Descriptors();
            // "Copy", for a file. For the history, any content will do.
            return new byte[] { 1, 0, 0, 0 };
        }

        byte[] Get(string kind)
        {
            byte[] content;
            if (!known.TryGetValue(kind, out content))
                known[kind] = content = Incoming.Get(offer, kind, -1).All();
            return content;
        }

        List<Message> Entries()
        {
            return Link.Json().Deserialize<List<Message>>(Encoding.UTF8.GetString(Get("files")));
        }

        long SizeOf(int place)
        {
            if (sizes == null)
            {
                sizes = new List<long>();
                foreach (Message entry in Entries()) sizes.Add(entry.Number("size"));
            }
            return sizes[place];
        }
        List<long> sizes;

        /// What Windows calls FILEGROUPDESCRIPTORW.
        byte[] Descriptors()
        {
            const int Size = 592, NameAt = 72, LongestName = 259;
            const uint HasAttributes = 4, HasSize = 0x40, ShowsProgress = 0x4000, IsUnicode = 0x80000000;
            List<Message> entries = Entries();
            var all = new byte[4 + Size * entries.Count];
            BitConverter.GetBytes(entries.Count).CopyTo(all, 0);
            for (int i = 0; i < entries.Count; i++)
            {
                int start = 4 + i * Size;
                bool isFolder = !entries[i].Has("size");
                long size = entries[i].Number("size");
                string name = string.Join("\\", entries[i].List("path"));
                if (name.Length > LongestName) throw new IOException("a name is too long: " + name);
                uint flags = HasAttributes | ShowsProgress | IsUnicode | (isFolder ? 0 : HasSize);
                BitConverter.GetBytes(flags).CopyTo(all, start);
                BitConverter.GetBytes((int)(isFolder ? FileAttributes.Directory : FileAttributes.Normal)).CopyTo(all, start + 36);
                BitConverter.GetBytes((uint)(size >> 32)).CopyTo(all, start + 64);
                BitConverter.GetBytes((uint)size).CopyTo(all, start + 68);
                Encoding.Unicode.GetBytes(name).CopyTo(all, start + NameAt);
            }
            return all;
        }

        public int QueryGetData(ref FORMATETC format)
        {
            foreach (FORMATETC known in formats)
                if (known.cfFormat == format.cfFormat && (known.tymed & format.tymed) != 0) return 0;
            return DV_E_FORMATETC;
        }

        public IEnumFORMATETC EnumFormatEtc(DATADIR direction)
        {
            if (direction != DATADIR.DATADIR_GET) throw new NotImplementedException();
            IEnumFORMATETC list;
            Marshal.ThrowExceptionForHR(SHCreateStdEnumFmtEtc((uint)formats.Count, formats.ToArray(), out list));
            return list;
        }

        public int GetCanonicalFormatEtc(ref FORMATETC format, out FORMATETC canonical)
        {
            canonical = format;
            canonical.ptd = IntPtr.Zero;
            return E_NOTIMPL;
        }

        public void SetData(ref FORMATETC format, ref STGMEDIUM medium, bool release)
        {
            // Explorer reports how it went. Nobody here needs to know.
            if (release) Memory.ReleaseStgMedium(ref medium);
        }

        public void GetDataHere(ref FORMATETC format, ref STGMEDIUM medium)
        {
            Marshal.ThrowExceptionForHR(E_NOTIMPL);
        }

        public int DAdvise(ref FORMATETC format, ADVF flags, IAdviseSink sink, out int connection)
        {
            connection = 0;
            return OLE_E_ADVISENOTSUPPORTED;
        }

        public void DUnadvise(int connection)
        {
            Marshal.ThrowExceptionForHR(OLE_E_ADVISENOTSUPPORTED);
        }

        public int EnumDAdvise(out IEnumSTATDATA list)
        {
            list = null;
            return OLE_E_ADVISENOTSUPPORTED;
        }
    }

    /// One of the host's files, which Explorer reads from start to end.
    sealed class RemoteFile : IStream
    {
        const int STG_E_INVALIDFUNCTION = unchecked((int)0x80030001);

        readonly long offer;
        readonly int place;
        readonly long size;
        Incoming content;
        long position;

        public RemoteFile(long offer, int place, long size)
        {
            this.offer = offer;
            this.place = place;
            this.size = size;
        }

        ~RemoteFile()
        {
            if (content != null) content.Dispose();
        }

        public void Read(byte[] data, int count, IntPtr read)
        {
            int got = 0;
            if (content == null) content = Incoming.Get(offer, "files", place);
            while (got < count)
            {
                int more = content.Read(data, got, count - got);
                if (more == 0) break;
                got += more;
            }
            position += got;
            // It would look complete otherwise.
            if (got < count && position < size) throw new IOException("the file ended too early");
            if (read != IntPtr.Zero) Marshal.WriteInt32(read, got);
        }

        public void Seek(long offset, int origin, IntPtr result)
        {
            long target = origin == 0 ? offset : origin == 1 ? position + offset : size + offset;
            // Going back means starting again, and going forward is not needed by anybody.
            if (target == 0 && position != 0)
            {
                content.Dispose();
                content = null;
                position = 0;
            }
            if (target != position) Marshal.ThrowExceptionForHR(STG_E_INVALIDFUNCTION);
            if (result != IntPtr.Zero) Marshal.WriteInt64(result, position);
        }

        public void Stat(out System.Runtime.InteropServices.ComTypes.STATSTG information, int flags)
        {
            const int IsStream = 2;
            information = new System.Runtime.InteropServices.ComTypes.STATSTG { type = IsStream, cbSize = size };
        }

        public void Write(byte[] data, int count, IntPtr written) { Refuse(); }
        public void SetSize(long size) { Refuse(); }
        public void CopyTo(IStream target, long count, IntPtr read, IntPtr written) { Refuse(); }
        public void Commit(int flags) { }
        public void Revert() { Refuse(); }
        public void LockRegion(long offset, long count, int kind) { Refuse(); }
        public void UnlockRegion(long offset, long count, int kind) { Refuse(); }
        public void Clone(out IStream copy) { copy = null; Refuse(); }

        static void Refuse()
        {
            Marshal.ThrowExceptionForHR(STG_E_INVALIDFUNCTION);
        }
    }
}
