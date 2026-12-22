// Runs programs for the Mac. crates/perp-agent-proto/src/run.rs describes how.

namespace Perpendiculars
{
    using System;
    using System.Collections.Generic;
    using System.ComponentModel;
    using System.Diagnostics;
    using System.IO;
    using System.Runtime.InteropServices;
    using System.Text;
    using System.Threading;

    static class Runner
    {
        const byte Output = 1, Errors = 2, Ended = 3, Failed = 4;

        [DllImport("kernel32.dll")]
        static extern IntPtr CreateJobObject(IntPtr attributes, IntPtr name);
        [DllImport("kernel32.dll")]
        static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
        [DllImport("kernel32.dll")]
        static extern bool TerminateJobObject(IntPtr job, uint code);
        [DllImport("kernel32.dll")]
        static extern bool CloseHandle(IntPtr handle);

        public static void Start(Message message)
        {
            var thread = new Thread(delegate()
            {
                try { Run(message); }
                catch (Exception error) { Log.Write("run: " + error.Message); }
            });
            thread.IsBackground = true;
            thread.Start();
        }

        static void Run(Message message)
        {
            var bring = new Message();
            bring["ticket"] = message.Number("ticket");
            using (Link link = Host.Open("bring", bring))
            {
                Process process;
                try
                {
                    process = Process.Start(new ProcessStartInfo
                    {
                        FileName = message.Text("program"),
                        Arguments = Line(message.Text("program"), message.List("arguments")),
                        WorkingDirectory = message.Text("folder") ?? Environment.GetFolderPath(Environment.SpecialFolder.UserProfile),
                        UseShellExecute = false,
                        CreateNoWindow = true,
                        RedirectStandardInput = true,
                        RedirectStandardOutput = true,
                        RedirectStandardError = true,
                    });
                }
                catch (Exception error)
                {
                    if (!(error is Win32Exception || error is IOException || error is InvalidOperationException)) throw;
                    byte[] reason = Encoding.UTF8.GetBytes(error.Message);
                    Send(link, Failed, reason, reason.Length);
                    return;
                }
                // So that whatever it starts itself can be ended with it.
                IntPtr job = CreateJobObject(IntPtr.Zero, IntPtr.Zero);
                AssignProcessToJobObject(job, process.Handle);
                var output = Pass(process.StandardOutput.BaseStream, link, Output);
                var errors = Pass(process.StandardError.BaseStream, link, Errors);
                bool isOver = false;
                var input = new Thread(delegate()
                {
                    try
                    {
                        using (Stream to = process.StandardInput.BaseStream)
                        {
                            var content = new Incoming(link);
                            link.Patience = 0;
                            var data = new byte[64 << 10];
                            int count;
                            while ((count = content.Read(data, 0, data.Length)) > 0)
                            {
                                try
                                {
                                    to.Write(data, 0, count);
                                    to.Flush();
                                }
                                // It does not have to read all of it.
                                catch (IOException) { }
                            }
                        }
                        // Notices when the host hangs up.
                        link.Read();
                    }
                    catch (Exception) { }
                    if (!Volatile.Read(ref isOver)) TerminateJobObject(job, 1);
                });
                input.IsBackground = true;
                input.Start();
                process.WaitForExit();
                int code = process.ExitCode;
                // A program that it left behind may keep them open.
                output.Join(2000);
                errors.Join(2000);
                Volatile.Write(ref isOver, true);
                Send(link, Ended, BitConverter.GetBytes(code), 4);
                // The host hangs up once it has heard that.
                input.Join(5000);
                CloseHandle(job);
                process.Dispose();
            }
        }

        static Thread Pass(Stream from, Link link, byte kind)
        {
            var thread = new Thread(delegate()
            {
                try
                {
                    var data = new byte[64 << 10];
                    int count;
                    while ((count = from.Read(data, 0, data.Length)) > 0) Send(link, kind, data, count);
                }
                catch (Exception) { }
            });
            thread.IsBackground = true;
            thread.Start();
            return thread;
        }

        static void Send(Link link, byte kind, byte[] data, int count)
        {
            var part = new byte[5 + count];
            part[0] = kind;
            BitConverter.GetBytes(count).CopyTo(part, 1);
            Buffer.BlockCopy(data, 0, part, 5, count);
            lock (link) link.Write(part, 0, part.Length);
        }

        static string Line(string program, List<string> arguments)
        {
            string name = program.Substring(program.LastIndexOfAny(new[] { '\\', '/' }) + 1).ToLowerInvariant();
            int run = arguments.FindIndex(argument => argument.ToLowerInvariant() == "/c" || argument.ToLowerInvariant() == "/k");
            if (run < 0 || (name != "cmd" && name != "cmd.exe")) return Join(arguments);
            // The command prompt does not know how others put quotation marks into arguments. With
            // "/s" it only takes away the outer two, and the rest stays as somebody typed it.
            List<string> rest = arguments.GetRange(run + 1, arguments.Count - run - 1);
            string command = rest.Count == 1
                ? rest[0]
                : string.Join(" ", rest.ConvertAll(part => part.IndexOf('"') < 0 && part.IndexOfAny(new[] { ' ', '\t' }) >= 0 ? '"' + part + '"' : part));
            return Join(arguments.GetRange(0, run)) + " /s " + arguments[run] + " \"" + command + '"';
        }

        /// One line, from which programs get the same arguments back.
        static string Join(List<string> arguments)
        {
            var line = new StringBuilder();
            foreach (string argument in arguments)
            {
                if (line.Length > 0) line.Append(' ');
                if (argument.Length > 0 && argument.IndexOfAny(new[] { ' ', '\t', '\n', '\v', '"' }) < 0)
                {
                    line.Append(argument);
                    continue;
                }
                line.Append('"');
                int slashes = 0;
                foreach (char letter in argument)
                {
                    if (letter == '\\')
                    {
                        slashes++;
                        continue;
                    }
                    // Only in front of a quotation mark do they mean anything else.
                    line.Append('\\', letter == '"' ? 2 * slashes + 1 : slashes);
                    slashes = 0;
                    line.Append(letter);
                }
                line.Append('\\', 2 * slashes).Append('"');
            }
            return line.ToString();
        }
    }
}
