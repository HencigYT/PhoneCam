package hu.phonecam;

import android.app.NativeActivity;
import android.graphics.SurfaceTexture;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraDevice;
import android.os.Handler;

import java.util.concurrent.Executor;

/**
 * The only Java left: what Rust cannot implement through JNI, namely abstract callback classes,
 * interfaces and the activity's own lifecycle methods. Everything is forwarded to event().
 */
public final class Callbacks extends NativeActivity {
    static {
        // NativeActivity loads the library too, but without binding the native method below.
        System.loadLibrary("phonecam");
    }

    private static native void event(long generation, int what, Object object, int code);

    static CameraDevice.StateCallback camera(final long generation) {
        return new CameraDevice.StateCallback() {
            @Override
            public void onOpened(CameraDevice device) {
                event(generation, 1, device, 0);
            }

            @Override
            public void onDisconnected(CameraDevice device) {
                event(generation, 2, device, 0);
            }

            @Override
            public void onError(CameraDevice device, int error) {
                event(generation, 3, device, error);
            }
        };
    }

    static CameraCaptureSession.StateCallback session(final long generation) {
        return new CameraCaptureSession.StateCallback() {
            @Override
            public void onConfigured(CameraCaptureSession session) {
                event(generation, 4, session, 0);
            }

            @Override
            public void onConfigureFailed(CameraCaptureSession session) {
                event(generation, 5, session, 0);
            }
        };
    }

    static Executor executor(Handler handler) {
        return handler::post;
    }

    static SurfaceTexture.OnFrameAvailableListener frames() {
        return texture -> event(0, 6, null, 0);
    }

    @Override
    protected void onResume() {
        super.onResume();
        event(0, 8, null, 0);
    }

    @Override
    protected void onPause() {
        // Before super: nothing is drawn any more once the native side has seen the pause.
        event(0, 7, null, 0);
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        // The native event loop cannot be started twice in one process, and it never ends by
        // itself: super.onDestroy() would wait for it forever.
        System.exit(0);
        super.onDestroy();
    }
}
