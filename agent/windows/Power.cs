namespace Perpendiculars
{
    using System;
    using System.Runtime.InteropServices;

    /// What Windows does when the Mac presses its power button, for example because its window was closed.
    ///
    /// Windows wants to sleep then. Our machine has no such state, so that Windows saves its memory
    /// to the disk instead, without asking any program, and at the next start it cannot use that.
    /// Everything that was open is lost. When it shuts down, programs can ask about unsaved work.
    static class Power
    {
        const uint Sleep = 1, Hibernate = 2, ShutDown = 3;
        static Guid buttons = new Guid("4f971e89-eebd-4455-a8de-9e59040e7347");
        static Guid powerButton = new Guid("7648efa3-dd9c-4e3e-b566-50f929386280");

        [DllImport("powrprof.dll")]
        static extern uint PowerGetActiveScheme(IntPtr key, out IntPtr scheme);
        [DllImport("powrprof.dll")]
        static extern uint PowerSetActiveScheme(IntPtr key, IntPtr scheme);
        [DllImport("powrprof.dll")]
        static extern uint PowerReadACValueIndex(IntPtr key, IntPtr scheme, ref Guid group, ref Guid setting, out uint value);
        [DllImport("powrprof.dll")]
        static extern uint PowerReadDCValueIndex(IntPtr key, IntPtr scheme, ref Guid group, ref Guid setting, out uint value);
        [DllImport("powrprof.dll")]
        static extern uint PowerWriteACValueIndex(IntPtr key, IntPtr scheme, ref Guid group, ref Guid setting, uint value);
        [DllImport("powrprof.dll")]
        static extern uint PowerWriteDCValueIndex(IntPtr key, IntPtr scheme, ref Guid group, ref Guid setting, uint value);
        [DllImport("kernel32.dll")]
        static extern IntPtr LocalFree(IntPtr memory);
        [DllImport("kernel32.dll", SetLastError = true)]
        static extern bool SetProcessShutdownParameters(uint level, uint flags);

        /// Has Windows end all programs of the user before this one. They can still ask about unsaved
        /// work then, and if the user goes on working, the agent has to be there.
        public static void EndLast()
        {
            const uint LastOfAll = 0x100;
            if (!SetProcessShutdownParameters(LastOfAll, 0)) Log.Write("cannot be the last to end: error " + Marshal.GetLastWin32Error());
        }

        /// Leaves it alone if the user has chosen something else that works.
        public static void SetUpButton()
        {
            IntPtr scheme;
            var error = PowerGetActiveScheme(IntPtr.Zero, out scheme);
            if (error == 0)
            {
                error = SetUpButton(scheme);
                LocalFree(scheme);
            }
            if (error != 0) Log.Write("the power button could not be set up: error " + error);
        }

        static uint SetUpButton(IntPtr scheme)
        {
            uint plugged, battery;
            var error = PowerReadACValueIndex(IntPtr.Zero, scheme, ref buttons, ref powerButton, out plugged);
            if (error != 0) return error;
            error = PowerReadDCValueIndex(IntPtr.Zero, scheme, ref buttons, ref powerButton, out battery);
            if (error != 0) return error;
            if (!LosesWork(plugged) && !LosesWork(battery)) return 0;
            if (LosesWork(plugged)) error = PowerWriteACValueIndex(IntPtr.Zero, scheme, ref buttons, ref powerButton, ShutDown);
            if (error == 0 && LosesWork(battery)) error = PowerWriteDCValueIndex(IntPtr.Zero, scheme, ref buttons, ref powerButton, ShutDown);
            // Only then it counts.
            if (error == 0) error = PowerSetActiveScheme(IntPtr.Zero, scheme);
            if (error == 0) Log.Write("the power button now shuts Windows down");
            return error;
        }

        static bool LosesWork(uint action)
        {
            return action == Sleep || action == Hibernate;
        }
    }
}
