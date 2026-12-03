using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32;

namespace SilkWarpWinHelper
{
    internal static class Win32Native
    {
        [StructLayout(LayoutKind.Sequential)]
        public struct RECT
        {
            public int Left;
            public int Top;
            public int Right;
            public int Bottom;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        public struct MONITORINFOEX
        {
            public int cbSize;
            public RECT rcMonitor;
            public RECT rcWork;
            public uint dwFlags;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string szDevice;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        public struct DISPLAY_DEVICE
        {
            public int cb;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string DeviceName;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
            public string DeviceString;
            public uint StateFlags;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
            public string DeviceID;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
            public string DeviceKey;
        }

        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
        public struct DEVMODEW
        {
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string dmDeviceName;
            public ushort dmSpecVersion;
            public ushort dmDriverVersion;
            public ushort dmSize;
            public ushort dmDriverExtra;
            public uint dmFields;
            public int dmPositionX;
            public int dmPositionY;
            public uint dmDisplayOrientation;
            public uint dmDisplayFixedOutput;
            public short dmColor;
            public short dmDuplex;
            public short dmYResolution;
            public short dmTTOption;
            public short dmCollate;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string dmFormName;
            public ushort dmLogPixels;
            public uint dmBitsPerPel;
            public uint dmPelsWidth;
            public uint dmPelsHeight;
            public uint dmDisplayFlags;
            public uint dmDisplayFrequency;
            public uint dmICMMethod;
            public uint dmICMIntent;
            public uint dmMediaType;
            public uint dmDitherType;
            public uint dmReserved1;
            public uint dmReserved2;
            public uint dmPanningWidth;
            public uint dmPanningHeight;
        }

        public delegate bool MonitorEnumProc(IntPtr hMonitor, IntPtr hdc, ref RECT rect, IntPtr data);

        [DllImport("user32.dll")]
        public static extern bool EnumDisplayMonitors(IntPtr hdc, IntPtr rect, MonitorEnumProc proc, IntPtr data);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern bool GetMonitorInfo(IntPtr hMonitor, ref MONITORINFOEX info);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern bool EnumDisplayDevices(string device, uint devNum, ref DISPLAY_DEVICE info, uint flags);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern bool EnumDisplaySettingsW(string lpszDeviceName, int iModeNum, ref DEVMODEW lpDevMode);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern bool LockWorkStation();

        [DllImport("sas.dll", SetLastError = true)]
        public static extern void SendSAS(bool asUser);

        [StructLayout(LayoutKind.Sequential)]
        public struct POINT
        {
            public int X;
            public int Y;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct MSG
        {
            public IntPtr hwnd;
            public uint message;
            public IntPtr wParam;
            public IntPtr lParam;
            public uint time;
            public POINT pt;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct KBDLLHOOKSTRUCT
        {
            public uint vkCode;
            public uint scanCode;
            public uint flags;
            public uint time;
            public UIntPtr dwExtraInfo;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct MOUSEINPUT
        {
            public int dx;
            public int dy;
            public uint mouseData;
            public uint dwFlags;
            public uint time;
            public IntPtr dwExtraInfo;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct KEYBDINPUT
        {
            public ushort wVk;
            public ushort wScan;
            public uint dwFlags;
            public uint time;
            public IntPtr dwExtraInfo;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct HARDWAREINPUT
        {
            public uint uMsg;
            public ushort wParamL;
            public ushort wParamH;
        }

        [StructLayout(LayoutKind.Explicit)]
        public struct INPUTUNION
        {
            [FieldOffset(0)]
            public MOUSEINPUT mi;
            [FieldOffset(0)]
            public KEYBDINPUT ki;
            [FieldOffset(0)]
            public HARDWAREINPUT hi;
        }

        [StructLayout(LayoutKind.Sequential)]
        public struct INPUT
        {
            public uint type;
            public INPUTUNION u;
        }

        public delegate IntPtr LowLevelKeyboardProc(int nCode, IntPtr wParam, IntPtr lParam);

        [DllImport("user32.dll")]
        public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);

        [DllImport("user32.dll")]
        public static extern bool GetClientRect(IntPtr hWnd, out RECT rect);

        [DllImport("user32.dll")]
        public static extern bool ClientToScreen(IntPtr hWnd, ref POINT lpPoint);

        [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        public static extern IntPtr LoadImageW(IntPtr hInst, string name, uint type, int cx, int cy, uint fuLoad);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern bool DestroyIcon(IntPtr hIcon);

        [DllImport("dwmapi.dll")]
        public static extern int DwmSetWindowAttribute(IntPtr hwnd, int dwAttribute, ref int pvAttribute, int cbAttribute);

        [DllImport("dwmapi.dll")]
        public static extern int DwmSetWindowAttribute(IntPtr hwnd, int dwAttribute, ref uint pvAttribute, int cbAttribute);

        [DllImport("user32.dll")]
        public static extern bool IsWindow(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool IsWindowVisible(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool IsIconic(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern IntPtr GetForegroundWindow();

        [DllImport("user32.dll")]
        public static extern bool SetForegroundWindow(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool BringWindowToTop(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern bool AllowSetForegroundWindow(int dwProcessId);

        [DllImport("user32.dll")]
        public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);

        [DllImport("kernel32.dll")]
        public static extern uint GetCurrentThreadId();

        [DllImport("user32.dll")]
        public static extern int GetWindowLong(IntPtr hWnd, int nIndex);

        [DllImport("user32.dll")]
        public static extern IntPtr MonitorFromWindow(IntPtr hWnd, uint dwFlags);

        [DllImport("user32.dll")]
        public static extern IntPtr GetAncestor(IntPtr hWnd, uint gaFlags);

        [DllImport("user32.dll")]
        public static extern short GetAsyncKeyState(int vKey);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern IntPtr SetWindowsHookEx(int idHook, LowLevelKeyboardProc lpfn, IntPtr hMod, uint dwThreadId);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern bool UnhookWindowsHookEx(IntPtr hhk);

        [DllImport("user32.dll")]
        public static extern IntPtr CallNextHookEx(IntPtr hhk, int nCode, IntPtr wParam, IntPtr lParam);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
        public static extern IntPtr GetModuleHandle(string lpModuleName);

        [DllImport("user32.dll")]
        public static extern int GetMessage(out MSG lpMsg, IntPtr hWnd, uint wMsgFilterMin, uint wMsgFilterMax);

        [DllImport("user32.dll")]
        public static extern bool PeekMessage(out MSG lpMsg, IntPtr hWnd, uint wMsgFilterMin, uint wMsgFilterMax, uint wRemoveMsg);

        [DllImport("user32.dll")]
        public static extern bool TranslateMessage(ref MSG lpMsg);

        [DllImport("user32.dll")]
        public static extern IntPtr DispatchMessage(ref MSG lpMsg);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern bool PostThreadMessage(uint idThread, uint Msg, IntPtr wParam, IntPtr lParam);

        [DllImport("user32.dll")]
        public static extern uint MapVirtualKey(uint uCode, uint uMapType);

        [DllImport("user32.dll")]
        public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern bool SetWindowTextW(IntPtr hWnd, string lpString);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern int GetWindowTextW(IntPtr hWnd, StringBuilder lpString, int nMaxCount);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern IntPtr SendMessageTimeoutW(
            IntPtr hWnd,
            uint Msg,
            IntPtr wParam,
            IntPtr lParam,
            uint fuFlags,
            uint uTimeout,
            out IntPtr lpdwResult
        );

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);

        [DllImport("user32.dll")]
        public static extern uint GetKeyboardLayoutList(int nBuff, [Out] IntPtr[] lpList);

        [DllImport("user32.dll")]
        public static extern IntPtr GetKeyboardLayout(uint idThread);

        [DllImport("user32.dll")]
        public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

        [DllImport("imm32.dll")]
        public static extern IntPtr ImmGetDefaultIMEWnd(IntPtr hWnd);

        [DllImport("user32.dll")]
        public static extern int GetSystemMetrics(int nIndex);

        [DllImport("user32.dll")]
        public static extern bool SetProcessDPIAware();

        [DllImport("user32.dll", SetLastError = true)]
        public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);

        public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

        [DllImport("user32.dll")]
        public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        public static extern int GetClassNameW(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);

        [DllImport("user32.dll")]
        public static extern IntPtr GetWindow(IntPtr hWnd, uint uCmd);
    }

    [ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E"), ClassInterface(ClassInterfaceType.None)]
    internal class MMDeviceEnumeratorComObject
    {
    }

    [ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    internal interface IMMDeviceEnumerator
    {
        [PreserveSig]
        int EnumAudioEndpoints(int dataFlow, int stateMask, out IntPtr devices);

        [PreserveSig]
        int GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice endpoint);

        [PreserveSig]
        int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IMMDevice device);

        [PreserveSig]
        int RegisterEndpointNotificationCallback(IntPtr client);

        [PreserveSig]
        int UnregisterEndpointNotificationCallback(IntPtr client);
    }

    [ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    internal interface IMMDevice
    {
        [PreserveSig]
        int Activate(ref Guid iid, int clsCtx, IntPtr activationParams, [MarshalAs(UnmanagedType.IUnknown)] out object interfacePtr);

        [PreserveSig]
        int OpenPropertyStore(int access, out IntPtr properties);

        [PreserveSig]
        int GetId([MarshalAs(UnmanagedType.LPWStr)] out string id);

        [PreserveSig]
        int GetState(out int state);
    }

    [ComImport, Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    internal interface IAudioEndpointVolume
    {
        [PreserveSig]
        int RegisterControlChangeNotify(IntPtr notify);

        [PreserveSig]
        int UnregisterControlChangeNotify(IntPtr notify);

        [PreserveSig]
        int GetChannelCount(out uint channelCount);

        [PreserveSig]
        int SetMasterVolumeLevel(float level, ref Guid eventContext);

        [PreserveSig]
        int SetMasterVolumeLevelScalar(float level, ref Guid eventContext);

        [PreserveSig]
        int GetMasterVolumeLevel(out float level);

        [PreserveSig]
        int GetMasterVolumeLevelScalar(out float level);

        [PreserveSig]
        int SetChannelVolumeLevel(uint channelNumber, float level, ref Guid eventContext);

        [PreserveSig]
        int SetChannelVolumeLevelScalar(uint channelNumber, float level, ref Guid eventContext);

        [PreserveSig]
        int GetChannelVolumeLevel(uint channelNumber, out float level);

        [PreserveSig]
        int GetChannelVolumeLevelScalar(uint channelNumber, out float level);

        [PreserveSig]
        int SetMute([MarshalAs(UnmanagedType.Bool)] bool mute, ref Guid eventContext);

        [PreserveSig]
        int GetMute([MarshalAs(UnmanagedType.Bool)] out bool mute);
    }

    internal static class CoreAudioHelper
    {
        private static IAudioEndpointVolume Open(out object enumeratorObj, out object deviceObj)
        {
            enumeratorObj = null;
            deviceObj = null;
            MMDeviceEnumeratorComObject enumerator = new MMDeviceEnumeratorComObject();
            enumeratorObj = enumerator;
            IMMDeviceEnumerator enumeratorInterface = (IMMDeviceEnumerator)enumerator;
            IMMDevice device;
            int hr = enumeratorInterface.GetDefaultAudioEndpoint(0, 1, out device);
            if (hr != 0 || device == null)
            {
                throw new COMException("GetDefaultAudioEndpoint failed", hr);
            }
            deviceObj = device;
            Guid iid = typeof(IAudioEndpointVolume).GUID;
            object volumeObj;
            hr = device.Activate(ref iid, 0, IntPtr.Zero, out volumeObj);
            if (hr != 0 || volumeObj == null)
            {
                throw new COMException("Activate failed", hr);
            }
            return (IAudioEndpointVolume)volumeObj;
        }

        public static bool GetMute()
        {
            object enumeratorObj = null;
            object deviceObj = null;
            object volumeObj = null;
            try
            {
                volumeObj = Open(out enumeratorObj, out deviceObj);
                IAudioEndpointVolume volume = (IAudioEndpointVolume)volumeObj;
                bool muted;
                int hr = volume.GetMute(out muted);
                if (hr != 0)
                {
                    throw new COMException("GetMute failed", hr);
                }
                return muted;
            }
            finally
            {
                if (volumeObj != null) Marshal.ReleaseComObject(volumeObj);
                if (deviceObj != null) Marshal.ReleaseComObject(deviceObj);
                if (enumeratorObj != null) Marshal.ReleaseComObject(enumeratorObj);
            }
        }

        public static bool SetMute(bool muted)
        {
            object enumeratorObj = null;
            object deviceObj = null;
            object volumeObj = null;
            try
            {
                volumeObj = Open(out enumeratorObj, out deviceObj);
                IAudioEndpointVolume volume = (IAudioEndpointVolume)volumeObj;
                Guid context = Guid.Empty;
                int hr = volume.SetMute(muted, ref context);
                if (hr != 0)
                {
                    throw new COMException("SetMute failed", hr);
                }
                bool current;
                hr = volume.GetMute(out current);
                if (hr != 0)
                {
                    throw new COMException("GetMute failed", hr);
                }
                return current;
            }
            finally
            {
                if (volumeObj != null) Marshal.ReleaseComObject(volumeObj);
                if (deviceObj != null) Marshal.ReleaseComObject(deviceObj);
                if (enumeratorObj != null) Marshal.ReleaseComObject(enumeratorObj);
            }
        }
    }

    internal static class DisplaysHelper
    {
        private static string EscapeJson(string value)
        {
            if (value == null) return "";
            StringBuilder sb = new StringBuilder(value.Length + 8);
            for (int i = 0; i < value.Length; i++)
            {
                char c = value[i];
                if (c == '\\') sb.Append('\\').Append('\\');
                else if (c == '"') sb.Append('\\').Append('"');
                else if (c == '\n') sb.Append('\\').Append('n');
                else if (c == '\r') sb.Append('\\').Append('r');
                else if (c == '\t') sb.Append('\\').Append('t');
                else if (c < ' ') sb.Append('\\').Append('u').Append(((int)c).ToString("x4"));
                else sb.Append(c);
            }
            return sb.ToString();
        }

        private static bool IsVirtual(string friendly, string deviceId, string driver)
        {
            string haystack = ((friendly ?? "") + " " + (deviceId ?? "") + " " + (driver ?? "")).ToLowerInvariant();
            return haystack.Contains("virtual")
                || haystack.Contains("sudomaker")
                || haystack.Contains("apollo")
                || haystack.Contains("indirect display")
                || haystack.Contains("usb mobile monitor")
                || haystack.Contains("iddsample");
        }

        public static string[] GetDisplayJsonLines()
        {
            List<string> lines = new List<string>();
            Dictionary<string, string> adapters = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);

            Win32Native.DISPLAY_DEVICE adapter = new Win32Native.DISPLAY_DEVICE();
            adapter.cb = Marshal.SizeOf(typeof(Win32Native.DISPLAY_DEVICE));
            uint adapterIndex = 0;
            while (Win32Native.EnumDisplayDevices(null, adapterIndex, ref adapter, 0))
            {
                if (!string.IsNullOrEmpty(adapter.DeviceName))
                {
                    adapters[adapter.DeviceName] = adapter.DeviceString;
                }
                adapter = new Win32Native.DISPLAY_DEVICE();
                adapter.cb = Marshal.SizeOf(typeof(Win32Native.DISPLAY_DEVICE));
                adapterIndex++;
            }

            int index = 0;
            Win32Native.MonitorEnumProc callback = delegate(IntPtr hMonitor, IntPtr hdc, ref Win32Native.RECT rect, IntPtr data)
            {
                Win32Native.MONITORINFOEX info = new Win32Native.MONITORINFOEX();
                info.cbSize = Marshal.SizeOf(typeof(Win32Native.MONITORINFOEX));
                if (!Win32Native.GetMonitorInfo(hMonitor, ref info)) return true;

                Win32Native.DISPLAY_DEVICE device = new Win32Native.DISPLAY_DEVICE();
                device.cb = Marshal.SizeOf(typeof(Win32Native.DISPLAY_DEVICE));
                string friendly = "";
                string deviceId = "";
                if (Win32Native.EnumDisplayDevices(info.szDevice, 0, ref device, 0))
                {
                    friendly = device.DeviceString;
                    deviceId = device.DeviceID;
                }

                string driver;
                if (!adapters.TryGetValue(info.szDevice, out driver))
                {
                    driver = "";
                }

                int width = info.rcMonitor.Right - info.rcMonitor.Left;
                int height = info.rcMonitor.Bottom - info.rcMonitor.Top;
                int refreshHz = 0;
                Win32Native.DEVMODEW devMode = new Win32Native.DEVMODEW();
                devMode.dmSize = (ushort)Marshal.SizeOf(typeof(Win32Native.DEVMODEW));
                if (Win32Native.EnumDisplaySettingsW(info.szDevice, -1, ref devMode) && devMode.dmPelsWidth > 0 && devMode.dmPelsHeight > 0)
                {
                    width = (int)devMode.dmPelsWidth;
                    height = (int)devMode.dmPelsHeight;
                    if (devMode.dmDisplayFrequency > 0 && devMode.dmDisplayFrequency <= 1000)
                    {
                        refreshHz = (int)devMode.dmDisplayFrequency;
                    }
                }

                bool primary = (info.dwFlags & 1) == 1;
                bool virtualMonitor = IsVirtual(friendly, deviceId, driver);

                StringBuilder sb = new StringBuilder();
                sb.Append("{");
                sb.Append("\"index\":").Append(index).Append(",");
                sb.Append("\"id\":\"").Append(EscapeJson(info.szDevice)).Append("\",");
                sb.Append("\"deviceName\":\"").Append(EscapeJson(info.szDevice)).Append("\",");
                sb.Append("\"friendlyName\":\"").Append(EscapeJson(friendly)).Append("\",");
                sb.Append("\"deviceId\":\"").Append(EscapeJson(deviceId)).Append("\",");
                sb.Append("\"driver\":\"").Append(EscapeJson(driver)).Append("\",");
                sb.Append("\"width\":").Append(width).Append(",");
                sb.Append("\"height\":").Append(height).Append(",");
                sb.Append("\"refreshHz\":").Append(refreshHz).Append(",");
                sb.Append("\"x\":").Append(info.rcMonitor.Left).Append(",");
                sb.Append("\"y\":").Append(info.rcMonitor.Top).Append(",");
                sb.Append("\"isPrimary\":").Append(primary ? "true" : "false").Append(",");
                sb.Append("\"isVirtual\":").Append(virtualMonitor ? "true" : "false").Append(",");
                sb.Append("\"active\":true");
                sb.Append("}");
                lines.Add(sb.ToString());
                index++;
                return true;
            };

            Win32Native.EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, callback, IntPtr.Zero);
            return lines.ToArray();
        }
    }

    internal static class SystemActionsHelper
    {
        public static int RunAction(string actionName)
        {
            string normalized = (actionName ?? "").Trim().ToLowerInvariant();
            if (normalized == "lock")
            {
                bool ok = Win32Native.LockWorkStation();
                Console.WriteLine(ok ? "<<<SILKWARP_ACTION:OK>>>" : "<<<SILKWARP_ACTION:FAILED>>>");
                return 0;
            }
            if (normalized == "show_desktop")
            {
                Type shellType = Type.GetTypeFromProgID("Shell.Application");
                if (shellType == null)
                {
                    Console.WriteLine("<<<SILKWARP_ACTION:FAILED>>>");
                    return 0;
                }
                object shellObj = null;
                try
                {
                    shellObj = Activator.CreateInstance(shellType);
                    shellType.InvokeMember("MinimizeAll", BindingFlags.InvokeMethod, null, shellObj, null);
                    Console.WriteLine("<<<SILKWARP_ACTION:OK>>>");
                }
                catch
                {
                    Console.WriteLine("<<<SILKWARP_ACTION:FAILED>>>");
                }
                finally
                {
                    if (shellObj != null && Marshal.IsComObject(shellObj))
                    {
                        Marshal.ReleaseComObject(shellObj);
                    }
                }
                return 0;
            }
            if (normalized == "sas")
            {
                try
                {
                    object policyObj = Registry.GetValue(
                        @"HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
                        "SoftwareSASGeneration",
                        null
                    );
                    if (policyObj == null || Convert.ToInt32(policyObj) < 2)
                    {
                        Console.WriteLine("<<<SILKWARP_SAS:DENIED>>>");
                        return 0;
                    }
                    Win32Native.SendSAS(false);
                    Console.WriteLine("<<<SILKWARP_SAS:OK>>>");
                }
                catch
                {
                    Console.WriteLine("<<<SILKWARP_SAS:DENIED>>>");
                }
                return 0;
            }
            if (normalized == "repair_ime")
            {
                string[] targets = new string[] { "TextInputHost", "ChsIME", "ctfmon" };
                for (int i = 0; i < targets.Length; i++)
                {
                    try
                    {
                        Process[] procs = Process.GetProcessesByName(targets[i]);
                        for (int j = 0; j < procs.Length; j++)
                        {
                            try
                            {
                                procs[j].Kill();
                            }
                            catch
                            {
                            }
                            finally
                            {
                                procs[j].Dispose();
                            }
                        }
                    }
                    catch
                    {
                    }
                }
                Thread.Sleep(150);
                try
                {
                    string windir = Environment.GetEnvironmentVariable("WINDIR");
                    if (string.IsNullOrEmpty(windir)) windir = @"C:\Windows";
                    string ctfmon = Path.Combine(windir, @"System32\ctfmon.exe");
                    if (File.Exists(ctfmon))
                    {
                        ProcessStartInfo psi = new ProcessStartInfo();
                        psi.FileName = ctfmon;
                        psi.UseShellExecute = false;
                        psi.CreateNoWindow = true;
                        psi.WindowStyle = ProcessWindowStyle.Hidden;
                        using (Process started = Process.Start(psi))
                        {
                        }
                    }
                }
                catch
                {
                }
                Console.WriteLine("<<<SILKWARP_ACTION:OK>>>");
                return 0;
            }

            Console.WriteLine("<<<SILKWARP_ACTION:FAILED>>>");
            return 1;
        }
    }

    internal static class KeyboardHookManager
    {
        private const int WhKeyboardLl = 13;
        private const int WmKeyDown = 0x0100;
        private const int WmSysKeyDown = 0x0104;
        private const uint WmQuit = 0x0012u;
        private const uint WmAppReinstallHook = 0x8001u;
        private const uint GaRoot = 2u;

        public const int PresetCtrlAltF = 0;
        public const int PresetAltEnter = 1;
        public const int PresetCtrlShiftF11 = 2;

        // Keep the hook delegate in a static field so GC never collects it.
        private static readonly Win32Native.LowLevelKeyboardProc HookProc = HookCallback;
        private static readonly ConcurrentQueue<string> HotkeyQueue = new ConcurrentQueue<string>();

        private static volatile int _targetPid = 0;
        private static long _overlayHwndRaw = 0L;
        private static volatile int _hotkeyPreset = PresetCtrlAltF;
        private static IntPtr _hookHandle = IntPtr.Zero;
        private static uint _hookThreadId = 0;
        private static long _lastFullscreenMs = 0L;
        private static long _lastBubbleMs = 0L;
        private static AutoResetEvent _signal = null;
        private static Thread _thread = null;

        public static int ParsePreset(string raw)
        {
            string norm = (raw ?? "").Trim().ToLowerInvariant();
            if (norm == "alt_enter") return PresetAltEnter;
            if (norm == "ctrl_shift_f11") return PresetCtrlShiftF11;
            return PresetCtrlAltF;
        }

        public static void SetPreset(string raw)
        {
            _hotkeyPreset = ParsePreset(raw);
        }

        public static void SetOverlayHwnd(long hwndRaw)
        {
            Interlocked.Exchange(ref _overlayHwndRaw, hwndRaw);
        }

        public static void Start(int targetPid, long overlayHwndRaw, string preset, AutoResetEvent signal)
        {
            Stop();
            _targetPid = targetPid;
            Interlocked.Exchange(ref _overlayHwndRaw, overlayHwndRaw);
            _hotkeyPreset = ParsePreset(preset);
            _signal = signal;

            ManualResetEvent ready = new ManualResetEvent(false);
            try
            {
                _thread = new Thread(HookThreadProc);
                _thread.IsBackground = true;
                _thread.Start(ready);
                ready.WaitOne(1000);
            }
            finally
            {
                ready.Close();
            }
        }

        public static void RequestReinstall()
        {
            uint tid = _hookThreadId;
            if (tid != 0u)
            {
                Win32Native.PostThreadMessage(tid, WmAppReinstallHook, IntPtr.Zero, IntPtr.Zero);
            }
        }

        public static bool TryDequeueEvent(out string action)
        {
            return HotkeyQueue.TryDequeue(out action);
        }

        public static void Stop()
        {
            uint tid = _hookThreadId;
            if (tid != 0u)
            {
                Win32Native.PostThreadMessage(tid, WmQuit, IntPtr.Zero, IntPtr.Zero);
            }
            Thread t = _thread;
            _thread = null;
            if (t != null)
            {
                try
                {
                    t.Join(300);
                }
                catch
                {
                }
            }
        }

        private static void InstallOrReinstallHook()
        {
            UninstallHook();
            IntPtr hMod = Win32Native.GetModuleHandle(null);
            _hookHandle = Win32Native.SetWindowsHookEx(WhKeyboardLl, HookProc, hMod, 0u);
        }

        private static void UninstallHook()
        {
            if (_hookHandle != IntPtr.Zero)
            {
                Win32Native.UnhookWindowsHookEx(_hookHandle);
                _hookHandle = IntPtr.Zero;
            }
        }

        private static void HookThreadProc(object state)
        {
            ManualResetEvent ready = (ManualResetEvent)state;
            _hookThreadId = Win32Native.GetCurrentThreadId();
            Win32Native.MSG msg;
            // Ensure the thread message queue exists before Start() signals ready.
            Win32Native.PeekMessage(out msg, IntPtr.Zero, 0u, 0u, 0u);
            InstallOrReinstallHook();
            ready.Set();
            try
            {
                while (Win32Native.GetMessage(out msg, IntPtr.Zero, 0u, 0u) > 0)
                {
                    if (msg.message == WmAppReinstallHook)
                    {
                        InstallOrReinstallHook();
                        continue;
                    }
                    Win32Native.TranslateMessage(ref msg);
                    Win32Native.DispatchMessage(ref msg);
                }
            }
            finally
            {
                UninstallHook();
                _hookThreadId = 0u;
            }
        }

        private static bool IsTargetOrOverlayForeground()
        {
            IntPtr fg = Win32Native.GetForegroundWindow();
            if (fg == IntPtr.Zero) return false;

            uint fgPid;
            Win32Native.GetWindowThreadProcessId(fg, out fgPid);
            if (_targetPid > 0 && fgPid == (uint)_targetPid)
            {
                return true;
            }

            long overlayRaw = Interlocked.Read(ref _overlayHwndRaw);
            if (overlayRaw != 0L)
            {
                IntPtr overlay = new IntPtr(overlayRaw);
                if (fg == overlay || Win32Native.GetAncestor(fg, GaRoot) == overlay)
                {
                    return true;
                }
            }
            return false;
        }

        private static bool MatchesFullscreenHotkey(int preset, bool ctrl, bool alt, bool shift, int vk)
        {
            if (preset == PresetAltEnter)
            {
                if (!ctrl && alt && !shift && vk == 0x0D) return true;
                return ctrl && alt && !shift && vk == 0x46;
            }
            if (preset == PresetCtrlShiftF11)
            {
                if (ctrl && !alt && shift && vk == 0x7A) return true;
                return ctrl && alt && !shift && vk == 0x46;
            }
            return ctrl && alt && !shift && (vk == 0x46 || vk == 0x0D);
        }

        private static bool TryConsumeCooldown(ref long lastMs, long cooldownMs)
        {
            long nowMs = (Stopwatch.GetTimestamp() * 1000L) / Stopwatch.Frequency;
            long prev = Interlocked.Read(ref lastMs);
            if (nowMs - prev < cooldownMs) return false;
            Interlocked.Exchange(ref lastMs, nowMs);
            return true;
        }

        private static void EnqueueHotkey(string action)
        {
            HotkeyQueue.Enqueue(action);
            AutoResetEvent sig = _signal;
            if (sig != null) sig.Set();
        }

        private static IntPtr HookCallback(int nCode, IntPtr wParam, IntPtr lParam)
        {
            if (nCode >= 0)
            {
                int w = wParam.ToInt32();
                if (w == WmKeyDown || w == WmSysKeyDown)
                {
                    // Zero-allocation read of KBDLLHOOKSTRUCT (vkCode at offset 0, flags at offset 8).
                    int vk = Marshal.ReadInt32(lParam, 0);
                    uint flags = (uint)Marshal.ReadInt32(lParam, 8);
                    if ((flags & 0x10u) == 0u)
                    {
                        if (vk == 0x46 || vk == 0x0D || vk == 0x7A || vk == 0x42)
                        {
                            if (IsTargetOrOverlayForeground())
                            {
                                bool ctrl = (Win32Native.GetAsyncKeyState(0x11) & 0x8000) != 0;
                                bool alt = ((Win32Native.GetAsyncKeyState(0x12) & 0x8000) != 0) || ((flags & 0x20u) != 0u);
                                bool shift = (Win32Native.GetAsyncKeyState(0x10) & 0x8000) != 0;
                                bool win = ((Win32Native.GetAsyncKeyState(0x5B) & 0x8000) != 0)
                                    || ((Win32Native.GetAsyncKeyState(0x5C) & 0x8000) != 0);

                                if (!win)
                                {
                                    if (ctrl && alt && !shift && vk == 0x42)
                                    {
                                        if (TryConsumeCooldown(ref _lastBubbleMs, 250L))
                                        {
                                            EnqueueHotkey("bubble");
                                        }
                                        return (IntPtr)1;
                                    }
                                    if (MatchesFullscreenHotkey(_hotkeyPreset, ctrl, alt, shift, vk))
                                    {
                                        if (TryConsumeCooldown(ref _lastFullscreenMs, 280L))
                                        {
                                            EnqueueHotkey("fullscreen");
                                        }
                                        return (IntPtr)1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            return Win32Native.CallNextHookEx(_hookHandle, nCode, wParam, lParam);
        }
    }

    internal static class WindowTrackerHelper
    {
        private const int PollIntervalMs = 200;
        private const uint WmClose = 0x0010;
        private const ushort VkControl = 0x11;
        private const ushort VkMenu = 0x12;
        private const ushort VkShift = 0x10;
        private const uint KeyeventfKeyup = 0x0002u;
        private const int GwlStyle = -16;
        private const int WsCaption = 0x00C00000;
        private const uint MonitorDefaultToNearest = 2u;

        private static readonly ConcurrentQueue<string> InputQueue = new ConcurrentQueue<string>();
        // Wakes the poll loop as soon as a command arrives so FOCUS/HOTKEY/CLOSE
        // run immediately instead of waiting out the rest of the 200 ms sleep.
        private static readonly AutoResetEvent InputSignal = new AutoResetEvent(false);
        private static volatile bool InputEof = false;

        private static void StartStdinReader()
        {
            Thread t = new Thread(delegate()
            {
                try
                {
                    string line;
                    while ((line = Console.In.ReadLine()) != null)
                    {
                        InputQueue.Enqueue(line);
                        InputSignal.Set();
                    }
                }
                catch
                {
                }
                InputEof = true;
                InputSignal.Set();
            });
            t.IsBackground = true;
            t.Start();
        }

        private static void EmitJson(string json)
        {
            Console.Out.WriteLine(json);
            Console.Out.Flush();
        }

        private const uint WmGetIcon = 0x007Fu;
        private const uint WmSetIcon = 0x0080u;
        private const uint ImageIcon = 1u;
        private const uint LrLoadFromFile = 0x0010u;
        private const int SmCxIcon = 11;
        private const int SmCyIcon = 12;
        private const int SmCxSmIcon = 49;
        private const int SmCySmIcon = 50;
        private const uint SwpFrameChanged = 0x0020u;
        private const uint SwpNoMove = 0x0002u;
        private const uint SwpNoSize = 0x0001u;
        private const uint SwpNoZOrder = 0x0004u;
        private const uint SwpNoActivate = 0x0010u;
        private const int DwmwaUseImmersiveDarkMode = 20;
        private const int DwmwaUseImmersiveDarkModeLegacy = 19;
        private const int DwmwaWindowCornerPreference = 33;
        private const int DwmwaBorderColor = 34;
        private const int DwmwaCaptionColor = 35;
        private const int DwmwaTextColor = 36;
        private const int DwmWcpDoNotRound = 1;
        private const int DwmWcpRound = 2;
        private const uint DwmColorNone = 0xFFFFFFFEu;
        private const uint SilkWarpCaptionColorRef = 0x001E140Du; // #0D141E
        private const uint SilkWarpTextColorRef = 0x00F0E8E2u;    // #E2E8F0
        private const uint SilkWarpBorderColorRef = 0x003D2C1Fu;  // #1F2C3D

        private static void ApplyDarkWindowChrome(IntPtr hwnd, bool fullscreen)
        {
            if (hwnd == IntPtr.Zero) return;
            try
            {
                int dark = 1;
                if (Win32Native.DwmSetWindowAttribute(hwnd, DwmwaUseImmersiveDarkMode, ref dark, sizeof(int)) != 0)
                {
                    Win32Native.DwmSetWindowAttribute(hwnd, DwmwaUseImmersiveDarkModeLegacy, ref dark, sizeof(int));
                }
            }
            catch
            {
            }
            try
            {
                uint caption = SilkWarpCaptionColorRef;
                Win32Native.DwmSetWindowAttribute(hwnd, DwmwaCaptionColor, ref caption, sizeof(uint));
            }
            catch
            {
            }
            try
            {
                uint text = SilkWarpTextColorRef;
                Win32Native.DwmSetWindowAttribute(hwnd, DwmwaTextColor, ref text, sizeof(uint));
            }
            catch
            {
            }
            try
            {
                uint border = fullscreen ? DwmColorNone : SilkWarpBorderColorRef;
                Win32Native.DwmSetWindowAttribute(hwnd, DwmwaBorderColor, ref border, sizeof(uint));
            }
            catch
            {
            }
            try
            {
                int corner = fullscreen ? DwmWcpDoNotRound : DwmWcpRound;
                Win32Native.DwmSetWindowAttribute(hwnd, DwmwaWindowCornerPreference, ref corner, sizeof(int));
            }
            catch
            {
            }
        }

        private static void ApplyWindowIcons(IntPtr hwnd, IntPtr hSmallIcon, IntPtr hBigIcon)
        {
            if (hwnd == IntPtr.Zero) return;
            try
            {
                bool changed = false;
                IntPtr res;
                if (hSmallIcon != IntPtr.Zero)
                {
                    IntPtr curSmall = IntPtr.Zero;
                    Win32Native.SendMessageTimeoutW(hwnd, WmGetIcon, (IntPtr)0, IntPtr.Zero, 0x0002u, 60u, out curSmall);
                    if (curSmall == IntPtr.Zero)
                    {
                        Win32Native.SendMessageTimeoutW(hwnd, WmSetIcon, (IntPtr)0, hSmallIcon, 0x0002u, 80u, out res);
                        changed = true;
                    }
                }
                if (hBigIcon != IntPtr.Zero)
                {
                    IntPtr curBig = IntPtr.Zero;
                    Win32Native.SendMessageTimeoutW(hwnd, WmGetIcon, (IntPtr)1, IntPtr.Zero, 0x0002u, 60u, out curBig);
                    if (curBig == IntPtr.Zero)
                    {
                        Win32Native.SendMessageTimeoutW(hwnd, WmSetIcon, (IntPtr)1, hBigIcon, 0x0002u, 80u, out res);
                        changed = true;
                    }
                }
                if (changed)
                {
                    Win32Native.SetWindowPos(
                        hwnd,
                        IntPtr.Zero,
                        0,
                        0,
                        0,
                        0,
                        SwpNoMove | SwpNoSize | SwpNoZOrder | SwpNoActivate | SwpFrameChanged
                    );
                }
            }
            catch
            {
            }
        }

        private static void EnsureWindowTitle(IntPtr hWnd, string desired)
        {
            if (hWnd == IntPtr.Zero || string.IsNullOrEmpty(desired)) return;
            try
            {
                StringBuilder sb = new StringBuilder(256);
                Win32Native.GetWindowTextW(hWnd, sb, sb.Capacity);
                string current = sb.ToString();
                if (string.IsNullOrEmpty(current) || current.IndexOf("Moonlight", StringComparison.OrdinalIgnoreCase) >= 0)
                {
                    if (!string.Equals(current, desired, StringComparison.Ordinal))
                    {
                        Win32Native.SetWindowTextW(hWnd, desired);
                    }
                }
            }
            catch
            {
            }
        }

        private static void SuppressLocalIme(IntPtr hWnd)
        {
            if (hWnd == IntPtr.Zero) return;
            try
            {
                IntPtr hImeWnd = Win32Native.ImmGetDefaultIMEWnd(hWnd);
                if (hImeWnd != IntPtr.Zero)
                {
                    IntPtr openStatus;
                    Win32Native.SendMessageTimeoutW(hImeWnd, 0x0283u, (IntPtr)0x0005, IntPtr.Zero, 0x0002u, 50u, out openStatus);
                    if (openStatus != IntPtr.Zero)
                    {
                        IntPtr r1;
                        Win32Native.SendMessageTimeoutW(hImeWnd, 0x0283u, (IntPtr)0x0006, IntPtr.Zero, 0x0002u, 50u, out r1);
                    }
                    IntPtr conv;
                    Win32Native.SendMessageTimeoutW(hImeWnd, 0x0283u, (IntPtr)0x0001, IntPtr.Zero, 0x0002u, 50u, out conv);
                    if ((conv.ToInt64() & 1L) != 0L)
                    {
                        IntPtr r2;
                        Win32Native.SendMessageTimeoutW(hImeWnd, 0x0283u, (IntPtr)0x0002, IntPtr.Zero, 0x0002u, 50u, out r2);
                    }
                }
                uint pid;
                uint tid = Win32Native.GetWindowThreadProcessId(hWnd, out pid);
                if (tid != 0)
                {
                    IntPtr cur = Win32Native.GetKeyboardLayout(tid);
                    if ((cur.ToInt64() & 0x3FFL) != 0x09L)
                    {
                        uint count = Win32Native.GetKeyboardLayoutList(0, null);
                        if (count > 0 && count <= 64)
                        {
                            IntPtr[] list = new IntPtr[count];
                            uint got = Win32Native.GetKeyboardLayoutList((int)count, list);
                            for (int i = 0; i < got; i++)
                            {
                                if ((list[i].ToInt64() & 0x3FFL) == 0x09L)
                                {
                                    Win32Native.PostMessageW(hWnd, 0x0050u, IntPtr.Zero, list[i]);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            catch
            {
            }
        }

        private static void FocusWindowReliably(IntPtr hWnd)
        {
            if (hWnd == IntPtr.Zero) return;
            try
            {
                IntPtr fg = Win32Native.GetForegroundWindow();
                if (fg == hWnd)
                {
                    Win32Native.BringWindowToTop(hWnd);
                    return;
                }
                uint fgPid;
                uint fgTid = fg != IntPtr.Zero ? Win32Native.GetWindowThreadProcessId(fg, out fgPid) : 0u;
                uint targetPid;
                uint targetTid = Win32Native.GetWindowThreadProcessId(hWnd, out targetPid);
                uint curTid = Win32Native.GetCurrentThreadId();
                bool attachedFg = false;
                bool attachedTarget = false;
                try
                {
                    if (fgTid != 0u && fgTid != curTid)
                    {
                        attachedFg = Win32Native.AttachThreadInput(curTid, fgTid, true);
                    }
                    if (targetTid != 0u && targetTid != curTid && targetTid != fgTid)
                    {
                        attachedTarget = Win32Native.AttachThreadInput(curTid, targetTid, true);
                    }
                    if (targetPid != 0u)
                    {
                        Win32Native.AllowSetForegroundWindow((int)targetPid);
                    }
                    Win32Native.BringWindowToTop(hWnd);
                    Win32Native.SetForegroundWindow(hWnd);
                }
                finally
                {
                    if (attachedTarget) Win32Native.AttachThreadInput(curTid, targetTid, false);
                    if (attachedFg) Win32Native.AttachThreadInput(curTid, fgTid, false);
                }
            }
            catch
            {
            }
        }

        private static bool IsWindowFullscreen(IntPtr hwnd, Win32Native.RECT wr, bool visible, bool minimized)
        {
            if (hwnd == IntPtr.Zero || !visible || minimized) return false;
            IntPtr hMon = Win32Native.MonitorFromWindow(hwnd, MonitorDefaultToNearest);
            if (hMon == IntPtr.Zero) return false;
            Win32Native.MONITORINFOEX mi = new Win32Native.MONITORINFOEX();
            mi.cbSize = Marshal.SizeOf(typeof(Win32Native.MONITORINFOEX));
            if (!Win32Native.GetMonitorInfo(hMon, ref mi)) return false;

            int style = Win32Native.GetWindowLong(hwnd, GwlStyle);
            bool hasCaption = (style & WsCaption) == WsCaption;
            if (hasCaption) return false;

            return wr.Left <= mi.rcMonitor.Left + 2
                && wr.Top <= mi.rcMonitor.Top + 2
                && wr.Right >= mi.rcMonitor.Right - 2
                && wr.Bottom >= mi.rcMonitor.Bottom - 2;
        }

        private static Win32Native.INPUT MakeKeyInput(ushort vk, uint flags)
        {
            Win32Native.INPUT inp = new Win32Native.INPUT();
            inp.type = 1u; // INPUT_KEYBOARD
            inp.u.ki.wVk = vk;
            inp.u.ki.wScan = (ushort)Win32Native.MapVirtualKey((uint)vk, 0u);
            inp.u.ki.dwFlags = flags;
            inp.u.ki.time = 0u;
            inp.u.ki.dwExtraInfo = IntPtr.Zero;
            return inp;
        }

        private static void WaitPhysicalHotkeyRelease()
        {
            int[] watchKeys = new int[] { 0x11, 0x12, 0x10, 0x46, 0x0D, 0x7A, 0x42 };
            for (int step = 0; step < 16; step++)
            {
                bool anyDown = false;
                for (int i = 0; i < watchKeys.Length; i++)
                {
                    if ((Win32Native.GetAsyncKeyState(watchKeys[i]) & 0x8000) != 0)
                    {
                        anyDown = true;
                        break;
                    }
                }
                if (!anyDown) return;
                Thread.Sleep(20);
            }
        }

        private static void SendHotkey(int vk)
        {
            WaitPhysicalHotkeyRelease();

            int cbSize = Marshal.SizeOf(typeof(Win32Native.INPUT));
            ushort key = (ushort)vk;
            Win32Native.INPUT[] down = new Win32Native.INPUT[]
            {
                MakeKeyInput(0x46, KeyeventfKeyup),
                MakeKeyInput(0x0D, KeyeventfKeyup),
                MakeKeyInput(0x7A, KeyeventfKeyup),
                MakeKeyInput(0x42, KeyeventfKeyup),
                MakeKeyInput(VkControl, 0u),
                MakeKeyInput(VkMenu, 0u),
                MakeKeyInput(VkShift, 0u),
                MakeKeyInput(key, 0u),
            };
            Win32Native.SendInput((uint)down.Length, down, cbSize);
            Thread.Sleep(30);

            Win32Native.INPUT[] up = new Win32Native.INPUT[]
            {
                MakeKeyInput(key, KeyeventfKeyup),
                MakeKeyInput(VkShift, KeyeventfKeyup),
                MakeKeyInput(VkMenu, KeyeventfKeyup),
                MakeKeyInput(VkControl, KeyeventfKeyup),
            };
            Win32Native.SendInput((uint)up.Length, up, cbSize);
        }

        private static int ResolveHotkeyVk(string action)
        {
            if (action == "FULLSCREEN") return 0x58; // X
            if (action == "PERF") return 0x53; // S
            if (action == "MOUSE") return 0x5A; // Z
            if (action == "MOUSE_MODE") return 0x4D; // M
            if (action == "SHOW_CURSOR") return 0x43; // C
            return 0;
        }

        private const uint GwOwner = 4u;

        private static bool IsSdlWindowClass(IntPtr hwnd)
        {
            if (hwnd == IntPtr.Zero) return false;
            try
            {
                StringBuilder sb = new StringBuilder(64);
                int len = Win32Native.GetClassNameW(hwnd, sb, sb.Capacity);
                if (len <= 0) return false;
                string cls = sb.ToString();
                return string.Equals(cls, "SDL_app", StringComparison.OrdinalIgnoreCase);
            }
            catch
            {
                return false;
            }
        }

        /// <summary>
        /// Finds the actual Moonlight SDL2 stream window (`SDL_app`) for `targetPid`,
        /// preventing `Process.MainWindowHandle` from latching onto Qt's hidden/transient
        /// launcher window (which previously broke both floating-bar anchoring and branding).
        /// </summary>
        private static IntPtr FindBestStreamWindow(int targetPid, out bool isSdl)
        {
            IntPtr bestHwnd = IntPtr.Zero;
            long bestScore = -1L;
            bool bestIsSdl = false;
            uint wantPid = (uint)targetPid;

            Win32Native.EnumWindowsProc cb = delegate(IntPtr h, IntPtr lParam)
            {
                uint pid;
                Win32Native.GetWindowThreadProcessId(h, out pid);
                if (pid != wantPid) return true;
                if (Win32Native.GetWindow(h, GwOwner) != IntPtr.Zero) return true;

                bool visible = Win32Native.IsWindowVisible(h);
                bool iconic = Win32Native.IsIconic(h);
                if (!visible && !iconic) return true;

                bool sdl = IsSdlWindowClass(h);
                Win32Native.RECT r;
                long area = 0L;
                if (Win32Native.GetWindowRect(h, out r))
                {
                    long w = Math.Max(0, r.Right - r.Left);
                    long ht = Math.Max(0, r.Bottom - r.Top);
                    if (!iconic && !sdl && (w < 200 || ht < 150)) return true;
                    area = w * ht;
                }

                long score;
                if (sdl && visible && !iconic)
                {
                    score = 2000000000L + area;
                }
                else if (sdl && iconic)
                {
                    score = 1000000000L;
                }
                else if (visible && !iconic)
                {
                    score = 100000000L + area;
                }
                else
                {
                    score = 10000000L;
                }

                if (score > bestScore)
                {
                    bestScore = score;
                    bestHwnd = h;
                    bestIsSdl = sdl;
                }
                return true;
            };

            try
            {
                Win32Native.EnumWindows(cb, IntPtr.Zero);
            }
            catch
            {
            }

            isSdl = bestIsSdl;
            return bestHwnd;
        }

        public static int RunTrack(string[] args)
        {
            int targetPid;
            if (args.Length < 2 || !int.TryParse(args[1], out targetPid) || targetPid <= 0)
            {
                return 1;
            }

            string desiredTitle = "";
            bool suppressLocalIme = true;
            long overlayHwndRaw = 0L;
            string fullscreenHotkey = "ctrl_alt_f";
            string iconPath = "";
            for (int i = 2; i < args.Length; i++)
            {
                string arg = args[i];
                if (arg == "--title-b64" && i + 1 < args.Length)
                {
                    string b64 = args[++i];
                    if (!string.IsNullOrEmpty(b64))
                    {
                        try
                        {
                            desiredTitle = Encoding.UTF8.GetString(Convert.FromBase64String(b64));
                        }
                        catch
                        {
                            desiredTitle = "";
                        }
                    }
                }
                else if (arg == "--no-suppress-ime")
                {
                    suppressLocalIme = false;
                }
                else if (arg == "--overlay-hwnd" && i + 1 < args.Length)
                {
                    long parsedHwnd;
                    if (long.TryParse(args[++i], out parsedHwnd))
                    {
                        overlayHwndRaw = parsedHwnd;
                    }
                }
                else if (arg == "--fullscreen-hotkey" && i + 1 < args.Length)
                {
                    fullscreenHotkey = args[++i] ?? "ctrl_alt_f";
                }
                else if (arg == "--icon-path" && i + 1 < args.Length)
                {
                    iconPath = (args[++i] ?? "").Trim();
                }
            }

            try
            {
                Win32Native.SetProcessDPIAware();
            }
            catch
            {
            }

            // Load SilkWarp's multi-DPI icon as a fallback for any tracked window that
            // did not set its own in-process WM_SETICON handle. Packaged Moonlight.exe
            // already embeds SilkWarp's multi-DPI icon at #1 and patches :/res/moonlight.svg,
            // so ApplyWindowIcons preserves Moonlight's native in-process HICON when present.
            IntPtr hSmallIcon = IntPtr.Zero;
            IntPtr hBigIcon = IntPtr.Zero;
            if (!string.IsNullOrEmpty(iconPath) && File.Exists(iconPath))
            {
                try
                {
                    int smW = Math.Max(16, Win32Native.GetSystemMetrics(SmCxSmIcon));
                    int smH = Math.Max(16, Win32Native.GetSystemMetrics(SmCySmIcon));
                    int bgW = Math.Max(32, Win32Native.GetSystemMetrics(SmCxIcon));
                    int bgH = Math.Max(32, Win32Native.GetSystemMetrics(SmCyIcon));
                    hSmallIcon = Win32Native.LoadImageW(IntPtr.Zero, iconPath, ImageIcon, smW, smH, LrLoadFromFile);
                    hBigIcon = Win32Native.LoadImageW(IntPtr.Zero, iconPath, ImageIcon, bgW, bgH, LrLoadFromFile);
                    if (hBigIcon == IntPtr.Zero)
                    {
                        hBigIcon = Win32Native.LoadImageW(IntPtr.Zero, iconPath, ImageIcon, 32, 32, LrLoadFromFile);
                    }
                }
                catch
                {
                    hSmallIcon = IntPtr.Zero;
                    hBigIcon = IntPtr.Zero;
                }
            }

            try
            {
                Process.GetCurrentProcess().PriorityClass = ProcessPriorityClass.AboveNormal;
            }
            catch
            {
            }

            StartStdinReader();
            KeyboardHookManager.Start(targetPid, overlayHwndRaw, fullscreenHotkey, InputSignal);

            bool hasLastRect = false;
            int lastX = 0, lastY = 0, lastW = 0, lastH = 0;
            int lastClientX = 0, lastClientY = 0, lastClientW = 0, lastClientH = 0;
            bool lastVisible = false, lastMinimized = false, lastForeground = false, lastFullscreen = false;
            IntPtr cachedHwnd = IntPtr.Zero;
            bool cachedIsSdl = false;
            long lastScanMs = 0L;
            bool exited = false;
            DateTime eofSince = DateTime.MinValue;
            IntPtr lastTitleHwnd = IntPtr.Zero;
            DateTime lastTitleSyncUtc = DateTime.MinValue;
            IntPtr lastChromeHwnd = IntPtr.Zero;
            bool lastChromeFullscreen = false;
            IntPtr lastIconHwnd = IntPtr.Zero;
            long iconReapplyDueMs = 0L;
            IntPtr lastImeHwnd = IntPtr.Zero;
            bool wasForeground = false;
            bool wasFullscreen = false;
            bool firstRect = true;
            long rehookDueMs = 0L;

            Process targetProc = null;
            try
            {
                targetProc = Process.GetProcessById(targetPid);
            }
            catch
            {
                KeyboardHookManager.Stop();
                EmitJson("{\"type\":\"exit\"}");
                return 0;
            }

            try
            {
                while (!exited)
                {
                    long loopNowMs = (Stopwatch.GetTimestamp() * 1000L) / Stopwatch.Frequency;
                    IntPtr hwnd = cachedHwnd;
                    try
                    {
                        // WaitForExit(0) checks the kernel process handle directly without
                        // calling Process.Refresh() / EnumWindows across the whole desktop.
                        if (targetProc.WaitForExit(0))
                        {
                            EmitJson("{\"type\":\"exit\"}");
                            break;
                        }
                        bool cachedValid = hwnd != IntPtr.Zero && Win32Native.IsWindow(hwnd);
                        bool cachedHiddenNotIconic = cachedValid && !Win32Native.IsWindowVisible(hwnd) && !Win32Native.IsIconic(hwnd);
                        bool needSdlUpgrade = !cachedIsSdl && (loopNowMs - lastScanMs >= 300L);
                        if (!cachedValid || cachedHiddenNotIconic || needSdlUpgrade)
                        {
                            lastScanMs = loopNowMs;
                            bool foundIsSdl;
                            IntPtr found = FindBestStreamWindow(targetPid, out foundIsSdl);
                            if (found == IntPtr.Zero && !cachedValid)
                            {
                                targetProc.Refresh();
                                found = targetProc.MainWindowHandle;
                                foundIsSdl = IsSdlWindowClass(found);
                            }
                            if (found != IntPtr.Zero)
                            {
                                if (found != cachedHwnd)
                                {
                                    cachedHwnd = found;
                                    cachedIsSdl = foundIsSdl;
                                    hasLastRect = false;
                                }
                                else
                                {
                                    cachedIsSdl = foundIsSdl;
                                }
                            }
                            else if (!cachedValid)
                            {
                                cachedHwnd = IntPtr.Zero;
                                cachedIsSdl = false;
                            }
                            hwnd = cachedHwnd;
                        }
                    }
                    catch
                    {
                        EmitJson("{\"type\":\"exit\"}");
                        break;
                    }

                    string hkAction;
                    while (KeyboardHookManager.TryDequeueEvent(out hkAction))
                    {
                        EmitJson("{\"type\":\"hotkey\",\"action\":\"" + hkAction + "\"}");
                    }

                    string cmd;
                    while (InputQueue.TryDequeue(out cmd))
                    {
                        string trimmed = (cmd ?? "").Trim();
                        string upper = trimmed.ToUpperInvariant();
                        if (upper == "QUIT")
                        {
                            exited = true;
                            break;
                        }
                        if (upper == "FOCUS")
                        {
                            if (hwnd != IntPtr.Zero)
                            {
                                FocusWindowReliably(hwnd);
                            }
                            continue;
                        }
                        if (upper == "CLOSE")
                        {
                            // WM_CLOSE lets Moonlight end the stream itself: it tells the
                            // host to stop sending immediately and logs its final stats,
                            // which TerminateProcess would skip.
                            if (hwnd != IntPtr.Zero)
                            {
                                Win32Native.PostMessageW(hwnd, WmClose, IntPtr.Zero, IntPtr.Zero);
                            }
                            continue;
                        }
                        if (upper.StartsWith("SET_HOTKEY:"))
                        {
                            KeyboardHookManager.SetPreset(trimmed.Substring(11));
                            continue;
                        }
                        if (upper.StartsWith("SET_OVERLAY:"))
                        {
                            long nextOverlay;
                            if (long.TryParse(trimmed.Substring(12).Trim(), out nextOverlay))
                            {
                                KeyboardHookManager.SetOverlayHwnd(nextOverlay);
                            }
                            continue;
                        }
                        if (upper.StartsWith("HOTKEY:"))
                        {
                            string action = upper.Substring(7).Trim();
                            if (hwnd != IntPtr.Zero && Win32Native.GetForegroundWindow() != hwnd)
                            {
                                FocusWindowReliably(hwnd);
                                Thread.Sleep(45);
                            }
                            int vk = ResolveHotkeyVk(action);
                            if (vk > 0)
                            {
                                SendHotkey(vk);
                            }
                        }
                    }
                    if (exited) break;

                    if (InputEof && InputQueue.IsEmpty)
                    {
                        if (eofSince == DateTime.MinValue) eofSince = DateTime.UtcNow;
                        if ((DateTime.UtcNow - eofSince).TotalSeconds >= 5.0) break;
                    }
                    else
                    {
                        eofSince = DateTime.MinValue;
                    }

                    long nowMs = (Stopwatch.GetTimestamp() * 1000L) / Stopwatch.Frequency;
                    if (rehookDueMs > 0L && nowMs >= rehookDueMs)
                    {
                        rehookDueMs = 0L;
                        KeyboardHookManager.RequestReinstall();
                    }

                    if (hwnd != IntPtr.Zero)
                    {
                        Win32Native.RECT wr;
                        Win32Native.RECT cr;
                        if (Win32Native.GetWindowRect(hwnd, out wr) && Win32Native.GetClientRect(hwnd, out cr))
                        {
                            int width = wr.Right - wr.Left;
                            int height = wr.Bottom - wr.Top;
                            if (width > 0 && height > 0)
                            {
                                bool visible = Win32Native.IsWindowVisible(hwnd);
                                bool minimized = Win32Native.IsIconic(hwnd);
                                bool foreground = (Win32Native.GetForegroundWindow() == hwnd);
                                bool fullscreen = IsWindowFullscreen(hwnd, wr, visible, minimized);

                                Win32Native.POINT clientOrigin = new Win32Native.POINT();
                                clientOrigin.X = 0;
                                clientOrigin.Y = 0;
                                if (!Win32Native.ClientToScreen(hwnd, ref clientOrigin))
                                {
                                    clientOrigin.X = wr.Left;
                                    clientOrigin.Y = wr.Top;
                                }

                                if (hwnd != lastChromeHwnd || fullscreen != lastChromeFullscreen)
                                {
                                    ApplyDarkWindowChrome(hwnd, fullscreen);
                                    if (!fullscreen && lastChromeFullscreen && (hSmallIcon != IntPtr.Zero || hBigIcon != IntPtr.Zero))
                                    {
                                        ApplyWindowIcons(hwnd, hSmallIcon, hBigIcon);
                                    }
                                    lastChromeHwnd = hwnd;
                                    lastChromeFullscreen = fullscreen;
                                }

                                if ((hwnd != lastIconHwnd || (iconReapplyDueMs > 0L && nowMs >= iconReapplyDueMs)) && (hSmallIcon != IntPtr.Zero || hBigIcon != IntPtr.Zero))
                                {
                                    bool isNewIconHwnd = (hwnd != lastIconHwnd);
                                    ApplyWindowIcons(hwnd, hSmallIcon, hBigIcon);
                                    lastIconHwnd = hwnd;
                                    iconReapplyDueMs = isNewIconHwnd ? (nowMs + 500L) : 0L;
                                }

                                if (!string.IsNullOrEmpty(desiredTitle))
                                {
                                    DateTime nowUtc = DateTime.UtcNow;
                                    if (hwnd != lastTitleHwnd || (!foreground && (nowUtc - lastTitleSyncUtc).TotalSeconds >= 10.0))
                                    {
                                        EnsureWindowTitle(hwnd, desiredTitle);
                                        lastTitleHwnd = hwnd;
                                        lastTitleSyncUtc = nowUtc;
                                    }
                                }

                                if (suppressLocalIme && (hwnd != lastImeHwnd || (!wasForeground && foreground)))
                                {
                                    SuppressLocalIme(hwnd);
                                    lastImeHwnd = hwnd;
                                }

                                if ((!wasForeground && foreground) || (!firstRect && fullscreen != wasFullscreen))
                                {
                                    // Re-seat our LL hook after SDL installs captureSystemKeys on focus/fullscreen entry.
                                    rehookDueMs = nowMs + 180L;
                                }
                                wasForeground = foreground;
                                wasFullscreen = fullscreen;
                                firstRect = false;

                                bool rectChanged =
                                    !hasLastRect ||
                                    wr.Left != lastX ||
                                    wr.Top != lastY ||
                                    width != lastW ||
                                    height != lastH ||
                                    clientOrigin.X != lastClientX ||
                                    clientOrigin.Y != lastClientY ||
                                    cr.Right != lastClientW ||
                                    cr.Bottom != lastClientH ||
                                    visible != lastVisible ||
                                    minimized != lastMinimized ||
                                    foreground != lastForeground ||
                                    fullscreen != lastFullscreen;

                                if (rectChanged)
                                {
                                    hasLastRect = true;
                                    lastX = wr.Left;
                                    lastY = wr.Top;
                                    lastW = width;
                                    lastH = height;
                                    lastClientX = clientOrigin.X;
                                    lastClientY = clientOrigin.Y;
                                    lastClientW = cr.Right;
                                    lastClientH = cr.Bottom;
                                    lastVisible = visible;
                                    lastMinimized = minimized;
                                    lastForeground = foreground;
                                    lastFullscreen = fullscreen;
                                    StringBuilder json = new StringBuilder(192);
                                    json.Append("{\"type\":\"rect\",");
                                    json.Append("\"x\":").Append(wr.Left).Append(",");
                                    json.Append("\"y\":").Append(wr.Top).Append(",");
                                    json.Append("\"width\":").Append(width).Append(",");
                                    json.Append("\"height\":").Append(height).Append(",");
                                    json.Append("\"clientX\":").Append(clientOrigin.X).Append(",");
                                    json.Append("\"clientY\":").Append(clientOrigin.Y).Append(",");
                                    json.Append("\"clientWidth\":").Append(cr.Right).Append(",");
                                    json.Append("\"clientHeight\":").Append(cr.Bottom).Append(",");
                                    json.Append("\"visible\":").Append(visible ? "true" : "false").Append(",");
                                    json.Append("\"minimized\":").Append(minimized ? "true" : "false").Append(",");
                                    json.Append("\"foreground\":").Append(foreground ? "true" : "false").Append(",");
                                    json.Append("\"fullscreen\":").Append(fullscreen ? "true" : "false");
                                    json.Append("}");
                                    EmitJson(json.ToString());
                                }
                            }
                        }
                    }

                    int waitMs = PollIntervalMs;
                    if (rehookDueMs > 0L)
                    {
                        long rem = rehookDueMs - ((Stopwatch.GetTimestamp() * 1000L) / Stopwatch.Frequency);
                        if (rem < 10L) waitMs = 10;
                        else if (rem < waitMs) waitMs = (int)rem;
                    }
                    InputSignal.WaitOne(waitMs);
                }
            }
            finally
            {
                KeyboardHookManager.Stop();
                if (hSmallIcon != IntPtr.Zero) Win32Native.DestroyIcon(hSmallIcon);
                if (hBigIcon != IntPtr.Zero) Win32Native.DestroyIcon(hBigIcon);
                if (targetProc != null)
                {
                    targetProc.Dispose();
                }
            }

            return 0;
        }
    }

    internal static class ProcessPriorityHelper
    {
        // Only SilkWarp's own streaming data-plane processes may be adjusted.
        private static readonly string[] AllowedNames = new string[] { "easytier-core", "apollo", "sunshine" };

        private static int Rank(ProcessPriorityClass value)
        {
            switch (value)
            {
                case ProcessPriorityClass.Idle: return 0;
                case ProcessPriorityClass.BelowNormal: return 1;
                case ProcessPriorityClass.Normal: return 2;
                case ProcessPriorityClass.AboveNormal: return 3;
                case ProcessPriorityClass.High: return 4;
                case ProcessPriorityClass.RealTime: return 5;
            }
            return 2;
        }

        private static bool TryParseTarget(string raw, out ProcessPriorityClass target)
        {
            string value = (raw ?? "").Trim().ToLowerInvariant();
            if (value == "normal") { target = ProcessPriorityClass.Normal; return true; }
            if (value == "abovenormal") { target = ProcessPriorityClass.AboveNormal; return true; }
            if (value == "high") { target = ProcessPriorityClass.High; return true; }
            target = ProcessPriorityClass.Normal;
            return false;
        }

        // priority <processName> <normal|abovenormal|high>
        // Raises (never lowers) the priority class of matching processes.
        public static int Run(string[] args)
        {
            string name = args.Length >= 2 ? (args[1] ?? "").Trim() : "";
            if (name.EndsWith(".exe", StringComparison.OrdinalIgnoreCase))
            {
                name = name.Substring(0, name.Length - 4);
            }
            bool allowed = false;
            for (int i = 0; i < AllowedNames.Length; i++)
            {
                if (string.Equals(AllowedNames[i], name, StringComparison.OrdinalIgnoreCase))
                {
                    allowed = true;
                    break;
                }
            }
            ProcessPriorityClass target;
            if (!allowed || args.Length < 3 || !TryParseTarget(args[2], out target))
            {
                Console.WriteLine("<<<SILKWARP_PRIORITY:INVALID>>>");
                return 2;
            }

            // The boot task runs easytier-core as SYSTEM; an elevated caller needs
            // SeDebugPrivilege to open it with PROCESS_SET_INFORMATION.
            try { Process.EnterDebugMode(); } catch { }

            int raised = 0;
            int already = 0;
            int failed = 0;
            Process[] procs = new Process[0];
            try { procs = Process.GetProcessesByName(name); } catch { }
            for (int i = 0; i < procs.Length; i++)
            {
                Process p = procs[i];
                try
                {
                    if (Rank(p.PriorityClass) >= Rank(target))
                    {
                        already++;
                    }
                    else
                    {
                        p.PriorityClass = target;
                        raised++;
                    }
                }
                catch
                {
                    failed++;
                }
                finally
                {
                    p.Dispose();
                }
            }

            try { Process.LeaveDebugMode(); } catch { }
            Console.WriteLine(string.Concat(
                "<<<SILKWARP_PRIORITY:raised=", raised.ToString(),
                ",already=", already.ToString(),
                ",failed=", failed.ToString(), ">>>"));
            return 0;
        }
    }

    internal static class ThumbnailCaptureHelper
    {
        private const int SM_CXSCREEN = 0;
        private const int SM_CYSCREEN = 1;

        private static ImageCodecInfo FindJpegEncoder()
        {
            ImageCodecInfo[] encoders = ImageCodecInfo.GetImageEncoders();
            for (int i = 0; i < encoders.Length; i++)
            {
                if (string.Equals(encoders[i].MimeType, "image/jpeg", StringComparison.OrdinalIgnoreCase))
                {
                    return encoders[i];
                }
            }
            return null;
        }

        public static int Run(string[] args)
        {
            int maxWidth = 320;
            if (args != null && args.Length >= 2)
            {
                int parsed;
                if (int.TryParse(args[1].Trim(), out parsed))
                {
                    maxWidth = Math.Max(160, Math.Min(640, parsed));
                }
            }

            try
            {
                Win32Native.SetProcessDPIAware();
            }
            catch
            {
            }

            try
            {
                int srcW = Win32Native.GetSystemMetrics(SM_CXSCREEN);
                int srcH = Win32Native.GetSystemMetrics(SM_CYSCREEN);
                if (srcW <= 0 || srcH <= 0)
                {
                    return 1;
                }

                int dstW = Math.Min(maxWidth, srcW);
                int dstH = Math.Max(1, (int)Math.Round(srcH * (dstW / (double)srcW)));

                using (Bitmap full = new Bitmap(srcW, srcH, PixelFormat.Format32bppArgb))
                {
                    using (Graphics g = Graphics.FromImage(full))
                    {
                        g.CopyFromScreen(0, 0, 0, 0, new Size(srcW, srcH), CopyPixelOperation.SourceCopy);
                    }

                    using (Bitmap scaled = new Bitmap(dstW, dstH, PixelFormat.Format24bppRgb))
                    {
                        using (Graphics gs = Graphics.FromImage(scaled))
                        {
                            gs.CompositingQuality = CompositingQuality.HighSpeed;
                            gs.InterpolationMode = InterpolationMode.HighQualityBilinear;
                            gs.PixelOffsetMode = PixelOffsetMode.Half;
                            gs.DrawImage(full, 0, 0, dstW, dstH);
                        }

                        using (MemoryStream ms = new MemoryStream())
                        {
                            ImageCodecInfo jpegCodec = FindJpegEncoder();
                            if (jpegCodec != null)
                            {
                                using (EncoderParameters encParams = new EncoderParameters(1))
                                {
                                    encParams.Param[0] = new EncoderParameter(System.Drawing.Imaging.Encoder.Quality, 68L);
                                    scaled.Save(ms, jpegCodec, encParams);
                                }
                            }
                            else
                            {
                                scaled.Save(ms, ImageFormat.Jpeg);
                            }

                            string b64 = Convert.ToBase64String(ms.ToArray());
                            Console.WriteLine("<<<SILKWARP_THUMB:" + dstW + "x" + dstH + ":" + b64 + ">>>");
                        }
                    }
                }
                return 0;
            }
            catch
            {
                return 1;
            }
        }
    }

    internal static class Program
    {
        [STAThread]
        private static int Main(string[] args)
        {
            try
            {
                Console.OutputEncoding = new UTF8Encoding(false);
                Console.InputEncoding = new UTF8Encoding(false);
            }
            catch
            {
            }

            if (args == null || args.Length == 0)
            {
                return 1;
            }

            string cmd = (args[0] ?? "").Trim().ToLowerInvariant();
            if (cmd == "ping")
            {
                Console.WriteLine("<<<SILKWARP_HELPER:OK>>>");
                return 0;
            }

            if (cmd == "displays")
            {
                Console.WriteLine("<<<SILKWARP_MONITORS>>>");
                try
                {
                    string[] lines = DisplaysHelper.GetDisplayJsonLines();
                    for (int i = 0; i < lines.Length; i++)
                    {
                        Console.WriteLine(lines[i]);
                    }
                }
                catch
                {
                }
                Console.WriteLine("<<<SILKWARP_END>>>");
                return 0;
            }

            if (cmd == "mute-get")
            {
                try
                {
                    bool muted = CoreAudioHelper.GetMute();
                    Console.WriteLine(muted ? "<<<SILKWARP_MUTE:true>>>" : "<<<SILKWARP_MUTE:false>>>");
                }
                catch
                {
                    Console.WriteLine("<<<SILKWARP_MUTE:false>>>");
                }
                return 0;
            }

            if (cmd == "mute-set")
            {
                bool targetMute = args.Length >= 2 && string.Equals(args[1].Trim(), "true", StringComparison.OrdinalIgnoreCase);
                try
                {
                    bool current = CoreAudioHelper.SetMute(targetMute);
                    Console.WriteLine(current ? "<<<SILKWARP_MUTE:true>>>" : "<<<SILKWARP_MUTE:false>>>");
                }
                catch
                {
                    Console.WriteLine("<<<SILKWARP_MUTE:false>>>");
                }
                return 0;
            }

            if (cmd == "action")
            {
                string actionName = args.Length >= 2 ? args[1] : "";
                return SystemActionsHelper.RunAction(actionName);
            }

            if (cmd == "track")
            {
                return WindowTrackerHelper.RunTrack(args);
            }

            if (cmd == "priority")
            {
                return ProcessPriorityHelper.Run(args);
            }

            if (cmd == "thumbnail")
            {
                return ThumbnailCaptureHelper.Run(args);
            }

            return 1;
        }
    }
}
