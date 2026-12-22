// The agent for Windows: one program for each signed-in user, without a window of its own.
//
// It is in C#, because every Windows 11 has a compiler for that. The disc with the tools brings
// these files, and "Set up" compiles them. They are read as one, so each keeps its "using" lines
// inside its namespace. The compiler knows C# 5 and nothing newer.
//
// The messages are described in crates/perp-agent-proto.

namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.IO;
    using System.Net.Sockets;
    using System.Text;
    using System.Threading;
    using System.Web.Script.Serialization;

    /// A message, or a part of one.
    class Message : Dictionary<string, object>
    {
        public string Text(string name)
        {
            object value;
            return TryGetValue(name, out value) ? value as string : null;
        }

        public long Number(string name)
        {
            object value;
            return TryGetValue(name, out value) && value != null ? Convert.ToInt64(value) : 0;
        }

        public int[] Numbers(string name)
        {
            var list = new List<int>();
            object value;
            if (TryGetValue(name, out value) && value is System.Collections.IEnumerable)
                foreach (object item in (System.Collections.IEnumerable)value) list.Add(Convert.ToInt32(item));
            return list.ToArray();
        }

        public bool Has(string name)
        {
            object value;
            return TryGetValue(name, out value) && value != null;
        }

        public List<string> List(string name)
        {
            var list = new List<string>();
            object value;
            if (TryGetValue(name, out value) && value is System.Collections.IEnumerable)
                foreach (object item in (System.Collections.IEnumerable)value) list.Add(item as string);
            return list;
        }
    }

    /// Where the host is, and what it wants to hear first.
    static class Host
    {
        public const string Build = "{build}";
        public const int Protocol = 1;

        static string address;
        static int port;
        static string secret;

        /// Reads two lines: the address with its port, and the secret.
        public static void Load(string path)
        {
            string[] lines = File.ReadAllLines(path);
            int colon = lines[0].LastIndexOf(':');
            address = lines[0].Substring(0, colon);
            port = int.Parse(lines[0].Substring(colon + 1));
            secret = lines[1].Trim();
        }

        /// Opens a connection for one purpose.
        public static Link Open(string wants, Message more)
        {
            var client = new TcpClient();
            try
            {
                // While the host is not there, nobody answers, and Windows would try for 21 seconds.
                if (!client.ConnectAsync(address, port).Wait(5000)) throw new IOException("no answer");
                client.NoDelay = true;
                var link = new Link(client);
                var wish = more ?? new Message();
                wish["wants"] = wants;
                var hello = new Message();
                hello["protocol"] = Protocol;
                hello["secret"] = secret;
                hello["build"] = Build;
                hello["wants"] = wish;
                link.Send(hello);
                link.Patience = 10000;
                link.Welcome = link.Read();
                if (link.Welcome == null) throw new IOException("the host hung up");
                if (link.Welcome.Text("answer") != "welcome")
                    throw new IOException("the host refused: " + link.Welcome.Text("reason"));
                return link;
            }
            catch
            {
                client.Close();
                throw;
            }
        }
    }

    /// One connection to the host.
    sealed class Link : IDisposable
    {
        const int LongestMessage = 1 << 20;

        readonly TcpClient client;
        readonly NetworkStream stream;
        readonly byte[] buffer = new byte[64 << 10];
        int start, end;

        public Message Welcome;

        public Link(TcpClient client)
        {
            this.client = client;
            stream = client.GetStream();
        }

        /// How many milliseconds the host may be silent. 0 means that it may be forever.
        public int Patience
        {
            set { client.ReceiveTimeout = value; }
        }

        public static JavaScriptSerializer Json()
        {
            return new JavaScriptSerializer { MaxJsonLength = int.MaxValue };
        }

        public void Send(Message message)
        {
            byte[] line = Encoding.UTF8.GetBytes(Json().Serialize(message) + "\n");
            lock (client) stream.Write(line, 0, line.Length);
        }

        /// The next message, or null at the end.
        public Message Read()
        {
            var line = new MemoryStream();
            for (;;)
            {
                if (start == end && !Fill()) return null;
                int newline = Array.IndexOf(buffer, (byte)'\n', start, end - start);
                int stop = newline < 0 ? end : newline;
                line.Write(buffer, start, stop - start);
                start = newline < 0 ? end : newline + 1;
                if (newline >= 0) break;
                if (line.Length > LongestMessage) throw new IOException("the message is too long");
            }
            return Json().Deserialize<Message>(Encoding.UTF8.GetString(line.ToArray()));
        }

        bool Fill()
        {
            start = 0;
            end = stream.Read(buffer, 0, buffer.Length);
            return end > 0;
        }

        public int ReadSome(byte[] data, int offset, int count)
        {
            if (start == end && !Fill()) throw new IOException("the connection ended too early");
            count = Math.Min(count, end - start);
            Buffer.BlockCopy(buffer, start, data, offset, count);
            start += count;
            return count;
        }

        public void Write(byte[] data, int offset, int count)
        {
            stream.Write(data, offset, count);
        }

        public void Dispose()
        {
            client.Close();
        }
    }

    /// Sends messages of which only the newest counts. A slow host holds up nobody: neither this program
    /// nor, because Windows waits for it at times, any other.
    sealed class Newest
    {
        readonly object turn = new object();
        Message waiting;

        public void Send(Link link, Message message)
        {
            waiting = message;
            ThreadPool.QueueUserWorkItem(delegate
            {
                lock (turn)
                {
                    Message newest = Interlocked.Exchange(ref waiting, null);
                    try { if (newest != null) link.Send(newest); }
                    catch (Exception) { }
                }
            });
        }
    }

    /// Content of any length arrives in pieces, so that it is clear whether all of it did.
    sealed class Incoming : Stream
    {
        const uint Failed = uint.MaxValue;
        const uint LargestPiece = 256 << 10;

        readonly Link link;
        int left;
        bool isOver;

        public Incoming(Link link)
        {
            this.link = link;
            link.Patience = 60000;
        }

        /// Gets something that the host has offered.
        public static Incoming Get(long offer, string kind, int file)
        {
            var piece = new Message();
            piece["offer"] = offer;
            piece["kind"] = kind;
            if (file >= 0) piece["file"] = file;
            return new Incoming(Host.Open("get", piece));
        }

        public byte[] All()
        {
            using (this)
            {
                var all = new MemoryStream();
                CopyTo(all, 64 << 10);
                return all.ToArray();
            }
        }

        public override int Read(byte[] data, int offset, int count)
        {
            if (isOver || count == 0) return 0;
            if (left == 0)
            {
                var length = new byte[4];
                for (int got = 0; got < 4;) got += link.ReadSome(length, got, 4 - got);
                uint piece = BitConverter.ToUInt32(length, 0);
                if (piece == Failed) throw new IOException("the host does not have it any more");
                if (piece > LargestPiece) throw new IOException("the host sends nonsense");
                if (piece == 0)
                {
                    isOver = true;
                    return 0;
                }
                left = (int)piece;
            }
            count = link.ReadSome(data, offset, Math.Min(count, left));
            left -= count;
            return count;
        }

        protected override void Dispose(bool disposing)
        {
            link.Dispose();
            base.Dispose(disposing);
        }

        public override bool CanRead { get { return true; } }
        public override bool CanSeek { get { return false; } }
        public override bool CanWrite { get { return false; } }
        public override long Length { get { throw new NotSupportedException(); } }
        public override long Position
        {
            get { throw new NotSupportedException(); }
            set { throw new NotSupportedException(); }
        }
        public override void Flush() { }
        public override long Seek(long offset, SeekOrigin origin) { throw new NotSupportedException(); }
        public override void SetLength(long value) { throw new NotSupportedException(); }
        public override void Write(byte[] data, int offset, int count) { throw new NotSupportedException(); }
    }

    static class Outgoing
    {
        /// Sends everything, or lets the host know that it did not work.
        public static void Send(Link link, Stream content)
        {
            var piece = new byte[4 + (64 << 10)];
            try
            {
                int count;
                while ((count = content.Read(piece, 4, piece.Length - 4)) > 0)
                {
                    BitConverter.GetBytes(count).CopyTo(piece, 0);
                    link.Write(piece, 0, 4 + count);
                }
            }
            catch
            {
                Fail(link);
                throw;
            }
            link.Write(new byte[4], 0, 4);
        }

        public static void Fail(Link link)
        {
            link.Write(new byte[] { 255, 255, 255, 255 }, 0, 4);
        }
    }
}
