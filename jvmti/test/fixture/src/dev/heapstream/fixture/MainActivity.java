package dev.heapstream.fixture;

import android.app.Activity;
import android.graphics.Canvas;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.view.View;

/**
 * Deterministic probe fixture. Every frame: redraw (so Choreographer.doFrame
 * fires continuously), ~2 ms of busy work in onDraw, and three calls to
 * {@link #work(String)} with identical arguments (redundancy). Every 500 ms a
 * main-looper Runnable sleeps 20 ms (a slow, blocking Handler message).
 */
public class MainActivity extends Activity {
    private final Handler handler = new Handler(Looper.getMainLooper());
    private int frames;

    private final Runnable slowMessage = new Runnable() {
        @Override
        public void run() {
            try {
                Thread.sleep(20);
            } catch (InterruptedException ignored) {
            }
            handler.postDelayed(this, 500);
        }
    };

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        View view = new View(this) {
            @Override
            protected void onDraw(Canvas canvas) {
                frames++;
                canvas.drawColor(0xFF000000 | ((frames * 7) & 0xFFFFFF));
                busy(2);
                work("same-key");
                work("same-key");
                work("same-key");
                try {
                    boom("frame " + frames);
                } catch (IllegalStateException expected) {
                    // Probe target that throws: exercises the exception path.
                }
                postInvalidateOnAnimation();
            }
        };
        setContentView(view);
        handler.post(slowMessage);
    }

    @Override
    protected void onDestroy() {
        handler.removeCallbacks(slowMessage);
        super.onDestroy();
    }

    /** Probe target that always throws (the hook must propagate it cleanly). */
    public String boom(String why) {
        throw new IllegalStateException(why);
    }

    /** Probe target: called with identical arguments (redundant work). */
    public String work(String key) {
        return key + frames;
    }

    static void busy(int ms) {
        long end = System.nanoTime() + ms * 1_000_000L;
        while (System.nanoTime() < end) {
            // spin
        }
    }
}
