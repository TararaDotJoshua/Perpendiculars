namespace Perpendiculars
{
    using System;
    using System.Drawing;
    using System.Drawing.Imaging;
    using System.IO;
    using System.Runtime.InteropServices;

    /// The bitmaps of Windows itself, with 32 bits for each pixel and blue in the lowest byte.
    static class Pictures
    {
        [StructLayout(LayoutKind.Sequential)]
        struct Info
        {
            public int Type, Width, Height, RowBytes;
            public ushort Planes, BitsPerPixel;
            public IntPtr Bits;
        }

        [StructLayout(LayoutKind.Sequential)]
        struct Form
        {
            public int Size, Width, Height;
            public ushort Planes, BitsPerPixel;
            public int Compression, Bytes, AcrossPerMeter, DownPerMeter, Colors, ImportantColors;

            public Form(int width, int height) : this()
            {
                Size = 40;
                Width = width;
                // The first row is at the top.
                Height = -height;
                Planes = 1;
                BitsPerPixel = 32;
            }
        }

        [DllImport("gdi32.dll", EntryPoint = "GetObjectW")]
        static extern int GetObject(IntPtr thing, int size, out Info info);
        [DllImport("gdi32.dll")]
        static extern bool DeleteObject(IntPtr thing);
        [DllImport("gdi32.dll")]
        static extern IntPtr CreateCompatibleDC(IntPtr canvas);
        [DllImport("gdi32.dll")]
        static extern bool DeleteDC(IntPtr canvas);
        [DllImport("gdi32.dll")]
        static extern IntPtr CreateDIBSection(IntPtr canvas, ref Form form, uint use, out IntPtr bits, IntPtr file, uint offset);
        [DllImport("gdi32.dll")]
        static extern IntPtr SelectObject(IntPtr canvas, IntPtr thing);
        [DllImport("gdi32.dll")]
        static extern bool GdiFlush();
        [DllImport("gdi32.dll")]
        static extern int GetDIBits(IntPtr canvas, IntPtr bitmap, uint first, uint count, int[] pixels, ref Form form, uint use);

        /// Empty if there is no such bitmap.
        public static Size SizeOf(IntPtr bitmap)
        {
            Info info;
            bool isKnown = GetObject(bitmap, Marshal.SizeOf(typeof(Info)), out info) != 0;
            return isKnown ? new Size(info.Width, info.Height) : Size.Empty;
        }

        public static void Release(IntPtr bitmap)
        {
            if (bitmap != IntPtr.Zero) DeleteObject(bitmap);
        }

        /// What `draw` leaves on a canvas of one colour, or nothing if it fails.
        public static int[] Draw(int width, int height, int ground, Predicate<IntPtr> draw)
        {
            var form = new Form(width, height);
            IntPtr canvas = CreateCompatibleDC(IntPtr.Zero), bits;
            IntPtr bitmap = CreateDIBSection(canvas, ref form, 0, out bits, IntPtr.Zero, 0);
            try
            {
                if (bitmap == IntPtr.Zero) return null;
                var pixels = new int[width * height];
                for (int at = 0; at < pixels.Length; at++) pixels[at] = ground;
                Marshal.Copy(pixels, 0, bits, pixels.Length);
                IntPtr before = SelectObject(canvas, bitmap);
                bool isDrawn = draw(canvas);
                GdiFlush();
                SelectObject(canvas, before);
                if (!isDrawn) return null;
                Marshal.Copy(bits, pixels, 0, pixels.Length);
                return pixels;
            }
            finally
            {
                Release(bitmap);
                DeleteDC(canvas);
            }
        }

        /// A bitmap whose colours are multiplied with their opacity, as those of icons are.
        public static byte[] Png(IntPtr bitmap)
        {
            Size size = SizeOf(bitmap);
            if (size.Width < 1 || size.Height < 1) return null;
            var form = new Form(size.Width, size.Height);
            var pixels = new int[size.Width * size.Height];
            IntPtr canvas = CreateCompatibleDC(IntPtr.Zero);
            int rows = GetDIBits(canvas, bitmap, 0, (uint)size.Height, pixels, ref form, 0);
            DeleteDC(canvas);
            if (rows != size.Height) return null;
            using (var picture = new Bitmap(size.Width, size.Height, PixelFormat.Format32bppPArgb))
            {
                BitmapData data = picture.LockBits(new Rectangle(Point.Empty, size), ImageLockMode.WriteOnly, picture.PixelFormat);
                Marshal.Copy(pixels, 0, data.Scan0, pixels.Length);
                picture.UnlockBits(data);
                var file = new MemoryStream();
                picture.Save(file, ImageFormat.Png);
                return file.ToArray();
            }
        }
    }
}
