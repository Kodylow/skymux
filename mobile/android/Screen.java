import android.app.UiAutomation;
import android.graphics.Rect;
import android.os.Build;
import android.os.HandlerThread;
import android.os.Looper;
import android.os.SystemClock;
import android.view.InputDevice;
import android.view.MotionEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Reads the screen for phone.py: for every empty line it is sent, it prints the visible views as one line
 * of JSON. A line with a view's id or text taps that view once it is at rest, and prints whether it did.
 * Tapping happens here because `input tap` takes long enough for the view to move away first.
 *
 * `uiautomator dump` does the same, but takes two seconds each time, because it starts anew and
 * waits until nothing has moved for a second. This connects once, the way uiautomator does.
 */
public final class Screen {
    public static void main(String[] args) throws Exception {
        // Android's own handler ends the program without a word.
        Thread.setDefaultUncaughtExceptionHandler((thread, problem) -> {
            problem.printStackTrace();
            System.exit(1);
        });
        answer();
        System.exit(0);
    }

    private static void answer() throws Exception {
        Looper.prepareMainLooper(); // Reading views needs one.
        HandlerThread thread = new HandlerThread("screen");
        thread.start();
        Object connection = Class.forName("android.app.UiAutomationConnection").getDeclaredConstructor().newInstance();
        UiAutomation automation = UiAutomation.class
                .getDeclaredConstructor(Looper.class, Class.forName("android.app.IUiAutomationConnection"))
                .newInstance(thread.getLooper(), connection);
        UiAutomation.class.getDeclaredMethod("connect").invoke(automation);
        BufferedReader asked = new BufferedReader(new InputStreamReader(System.in));
        for (String name; (name = asked.readLine()) != null; ) {
            System.out.println(name.isEmpty() ? read(automation) : tap(automation, name));
        }
    }

    private static JSONArray read(UiAutomation automation) throws Exception {
        if (Build.VERSION.SDK_INT >= 34) {
            automation.clearCache();
        } else {
            Class<?> client = Class.forName("android.view.accessibility.AccessibilityInteractionClient");
            client.getMethod("clearCache").invoke(client.getMethod("getInstance").invoke(null));
        }
        JSONArray views = new JSONArray();
        AccessibilityNodeInfo root = automation.getRootInActiveWindow();
        if (root != null) {
            Rect window = new Rect();
            root.getBoundsInScreen(window);
            add(root, window, views);
        }
        return views;
    }

    private static boolean tap(UiAutomation automation, String name) throws Exception {
        JSONArray before = boundsOf(automation, name);
        Thread.sleep(100);
        JSONArray at = boundsOf(automation, name);
        if (at == null || !at.equals(before)) {
            return false;
        }
        float x = (at.getInt(0) + at.getInt(2)) / 2f;
        float y = (at.getInt(1) + at.getInt(3)) / 2f;
        long now = SystemClock.uptimeMillis();
        for (int action : new int[] {MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP}) {
            MotionEvent touch = MotionEvent.obtain(now, SystemClock.uptimeMillis(), action, x, y, 0);
            touch.setSource(InputDevice.SOURCE_TOUCHSCREEN);
            if (!automation.injectInputEvent(touch, true)) {
                throw new IllegalStateException("Android refused a tap on " + name);
            }
        }
        return true;
    }

    private static JSONArray boundsOf(UiAutomation automation, String name) throws Exception {
        JSONArray views = read(automation);
        for (int i = 0; i < views.length(); i++) {
            JSONObject view = views.getJSONObject(i);
            if (name.equals(view.optString("resource-id")) || name.equals(view.optString("text"))) {
                return view.getJSONArray("bounds");
            }
        }
        return null;
    }

    private static void add(AccessibilityNodeInfo view, Rect window, JSONArray views) throws Exception {
        Rect bounds = new Rect();
        view.getBoundsInScreen(bounds);
        if (!bounds.intersect(window)) {
            bounds.setEmpty();
        }
        views.put(new JSONObject()
                .put("resource-id", view.getViewIdResourceName())
                .put("text", view.getText())
                .put("content-desc", view.getContentDescription())
                .put("checked", String.valueOf(view.isChecked()))
                .put("bounds", new JSONArray(new int[] {bounds.left, bounds.top, bounds.right, bounds.bottom})));
        for (int i = 0; i < view.getChildCount(); i++) {
            AccessibilityNodeInfo child = view.getChild(i);
            if (child != null && child.isVisibleToUser()) {
                add(child, window, views);
            }
        }
    }
}
