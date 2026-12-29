import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.URL;
import java.net.HttpURLConnection;
import java.io.InputStream;
import java.util.Arrays;

/**
 * An app that ignores Android's proxy setting, for test-vpn.py. Loads one page and prints its status,
 * the address the app saw, the size and the seconds. With "proxy", it uses SkyMux's proxy instead,
 * as an app that obeys the setting does. With "paced", it takes in 10 MB a second at most and
 * 50 MB in all, so that a large file lasts a while on any network.
 */
public final class OtherApp {
    private static final long PACED_BYTES_PER_MS = 10_000;
    private static final long PACED_BYTES = 50_000_000;

    public static void main(String[] args) {
        try {
            load(args);
        } catch (Exception failure) {
            System.out.println(failure.toString().replace('\n', ' '));
        }
        System.exit(0);
    }

    private static void load(String[] args) throws Exception {
        URL url = new URL(args[0]);
        int timeout = Integer.parseInt(args[1]) * 1000;
        boolean usesProxy = Arrays.asList(args).contains("proxy");
        boolean isPaced = Arrays.asList(args).contains("paced");
        long started = System.nanoTime();
        String address = usesProxy ? "proxy" : InetAddress.getByName(url.getHost()).getHostAddress();
        Proxy proxy = usesProxy
                ? new Proxy(Proxy.Type.HTTP, new InetSocketAddress("127.0.0.1", 8080))
                : Proxy.NO_PROXY;
        HttpURLConnection connection = (HttpURLConnection) url.openConnection(proxy);
        connection.setConnectTimeout(timeout);
        connection.setReadTimeout(timeout);
        int status = connection.getResponseCode();
        long size = 0;
        long bodyStarted = System.nanoTime();
        try (InputStream body = connection.getInputStream()) {
            byte[] buffer = new byte[65536];
            long most = isPaced ? PACED_BYTES : Long.MAX_VALUE;
            for (int read; (read = body.read(buffer, 0, (int) Math.min(buffer.length, most - size))) > 0; ) {
                size += read;
                long early = size / PACED_BYTES_PER_MS - (System.nanoTime() - bodyStarted) / 1_000_000;
                if (isPaced && early > 0) {
                    Thread.sleep(early);
                }
            }
        }
        double seconds = (System.nanoTime() - started) / 1e9;
        System.out.printf("%d %s %d %.2f%n", status, address, size, seconds);
    }
}
