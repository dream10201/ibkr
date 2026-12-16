import java.awt.Component;
import java.awt.Container;
import java.awt.EventQueue;
import java.awt.Window;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Timer;
import java.util.TimerTask;
import javax.crypto.Mac;
import javax.crypto.spec.SecretKeySpec;
import javax.swing.JButton;
import javax.swing.JLabel;
import javax.swing.JPanel;
import javax.swing.JTextField;

public final class GatewayAgent extends TimerTask {
    private static final int PERIOD = 30;
    private static final int MAX_ATTEMPTS = 3;
    private static final int SETTLED_SECONDS = 120;
    private static final int RECLAIM_SECONDS = 300;
    private static final List<String> TAKEOVER =
        List.of("Continue Login", "Reconnect This Session", "Disconnect Other Session");

    private final byte[] key;
    private final Path attempts;
    private long prompted;
    private boolean suspended;
    private long conflict;

    private record Prompt(JTextField field, JButton ok) {}

    private GatewayAgent(String secret, Path attempts) {
        this.key = decode(secret);
        this.attempts = attempts;
    }

    public static void premain(String dir) throws IOException {
        Path secret = Path.of(dir, "totp");
        GatewayAgent agent = new GatewayAgent(
            Files.exists(secret) ? Files.readString(secret) : "", Path.of(dir, "totp.attempts"));
        new Timer("gateway-agent", true).schedule(agent, 1000, 1000);
    }

    @Override
    public void run() {
        EventQueue.invokeLater(() -> {
            // 事件线程上的未捕获异常会使 IBC 退出网关。
            try {
                Prompt prompt = null;
                JButton takeover = null;
                for (Window window : Window.getWindows()) {
                    if (!window.isShowing()) continue;
                    List<Component> parts = parts(window);
                    if (prompt == null) prompt = prompt(parts);
                    if (takeover == null) takeover = button(parts, TAKEOVER);
                }
                long now = System.currentTimeMillis() / 1000;
                reclaim(takeover, now);
                if (key.length > 0) answer(prompt, now);
            } catch (Exception e) {
                System.out.println("Agent failed: " + e);
            }
        });
    }

    private static List<Component> parts(Container root) {
        List<Component> parts = new ArrayList<>(List.of(root));
        for (int i = 0; i < parts.size(); i++) {
            if (parts.get(i) instanceof Container parent) parts.addAll(List.of(parent.getComponents()));
        }
        return parts;
    }

    private static JButton button(List<Component> parts, List<String> captions) {
        for (Component part : parts) {
            if (part instanceof JButton button && button.getText() != null && captions.contains(button.getText())) {
                return button;
            }
        }
        return null;
    }

    private static Prompt prompt(List<Component> parts) {
        boolean matched = false;
        JTextField field = null;
        for (Component part : parts) {
            if (part instanceof JLabel label && label.getText() != null) {
                matched |= label.getText().toLowerCase(Locale.ROOT).contains("authenticator app code");
            } else if (part instanceof JTextField text && text.isEnabled()) {
                field = text;
            }
        }
        JButton ok = button(parts, List.of("OK"));
        return matched && field != null && ok != null ? new Prompt(field, ok) : null;
    }

    private void reclaim(JButton takeover, long now) {
        if (takeover == null) {
            conflict = 0;
            return;
        }
        if (conflict == 0) {
            conflict = now;
            System.out.println("Session conflict");
        }
        if (now - conflict < RECLAIM_SECONDS) return;
        conflict = now;
        System.out.println("Session reclaim");
        takeover.doClick();
    }

    // 登录失败后 IBC 会立即重启 JVM 并重新登录，连续失败次数需保存在进程外，以免触发账户锁定。
    // 窗口关闭后进程持续运行即视为验证成功。
    private void answer(Prompt prompt, long now) throws Exception {
        if (prompt == null) {
            if (prompted > 0 && now - prompted > SETTLED_SECONDS) {
                Files.deleteIfExists(attempts);
                prompted = 0;
                suspended = false;
            }
            return;
        }
        prompted = now;
        List<String> used = Files.exists(attempts) ? Files.readAllLines(attempts) : List.of();
        int count = used.size();
        if (count >= MAX_ATTEMPTS) {
            if (!suspended) System.out.println("TOTP suspended");
            suspended = true;
            return;
        }
        long step = now / PERIOD;
        boolean early = count > 0 && step < Long.parseLong(used.get(count - 1)) + 2L * count;
        if (early || now % PERIOD > PERIOD - 5) return;
        Files.writeString(attempts, step + "\n", StandardOpenOption.CREATE, StandardOpenOption.APPEND);
        prompt.field().setText(code(step));
        System.out.println("TOTP submitted");
        prompt.ok().doClick();
    }

    private String code(long step) throws Exception {
        Mac mac = Mac.getInstance("HmacSHA1");
        mac.init(new SecretKeySpec(key, "HmacSHA1"));
        byte[] hash = mac.doFinal(ByteBuffer.allocate(8).putLong(step).array());
        int value = ByteBuffer.wrap(hash).getInt(hash[19] & 15) & Integer.MAX_VALUE;
        return String.valueOf(1_000_000 + value % 1_000_000).substring(1);
    }

    private static byte[] decode(String base32) {
        ByteBuffer key = ByteBuffer.allocate(base32.length() * 5 / 8);
        int bits = 0;
        int value = 0;
        for (char c : base32.toCharArray()) {
            value = value << 5 | "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".indexOf(c);
            bits += 5;
            if (bits >= 8) {
                bits -= 8;
                key.put((byte) (value >> bits));
            }
        }
        return key.array();
    }

    public static void main(String[] args) throws Exception {
        String secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        Path attempts = Files.createTempDirectory("agent").resolve("attempts");
        GatewayAgent agent = new GatewayAgent(secret, attempts);
        assert agent.code(59 / PERIOD).equals("287082");
        assert agent.code(1234567890 / PERIOD).equals("005924");

        JLabel label = new JLabel("Enter SMS Authentication Code");
        JTextField field = new JTextField();
        JButton ok = new JButton("OK");
        JPanel dialog = new JPanel();
        for (Component part : List.of(label, field, ok)) dialog.add(part);
        assert prompt(parts(dialog)) == null;
        label.setText("Enter Mobile Authenticator app code");
        Prompt prompt = prompt(parts(dialog));

        List<String> submitted = new ArrayList<>();
        ok.addActionListener(event -> submitted.add(field.getText()));
        for (long now : new long[] {59, 60, 61, 90, 120}) agent.answer(prompt, now);
        assert submitted.equals(List.of(agent.code(2), agent.code(4)));

        GatewayAgent restarted = new GatewayAgent(secret, attempts);
        restarted.answer(null, 1000);
        for (long now : new long[] {210, 240, 600}) restarted.answer(prompt, now);
        assert submitted.size() == 3;
        restarted.answer(null, 721);
        restarted.answer(prompt, 750);
        assert submitted.size() == 4;

        ok.setText("Reconnect This Session");
        JButton takeover = button(parts(dialog), TAKEOVER);
        for (long now : new long[] {1000, 1299, 1300, 1301, 1600}) agent.reclaim(takeover, now);
        assert submitted.size() == 6;
        agent.reclaim(null, 1700);
        for (long now : new long[] {1800, 2099}) agent.reclaim(takeover, now);
        assert submitted.size() == 6;
    }
}
