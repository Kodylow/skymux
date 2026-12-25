import android.app.UiAutomation;
import android.graphics.Rect;
import android.os.HandlerThread;
import android.os.Looper;
import android.view.accessibility.AccessibilityNodeInfo;
import java.io.BufferedReader;
import java.io.InputStreamReader;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Reads the screen for test-vpn.py: for every line it is sent, it prints the visible views as one line
 * of JSON. `uiautomator dump` does the same, but takes two seconds each time, because it starts anew and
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
        while (asked.readLine() != null) {
            automation.clearCache();
            JSONArray views = new JSONArray();
            AccessibilityNodeInfo root = automation.getRootInActiveWindow();
            if (root != null) {
                Rect window = new Rect();
                root.getBoundsInScreen(window);
                add(root, window, views);
            }
            System.out.println(views);
        }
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
