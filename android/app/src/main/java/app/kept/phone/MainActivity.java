package app.kept.phone;

import android.Manifest;
import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.Settings;
import android.view.View;
import android.view.Window;
import android.webkit.JavascriptInterface;
import android.webkit.MimeTypeMap;
import android.webkit.WebResourceRequest;
import android.webkit.WebResourceResponse;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.TextView;
import android.widget.Toast;

import androidx.core.content.FileProvider;
import androidx.core.graphics.Insets;
import androidx.core.view.ViewCompat;
import androidx.core.view.WindowCompat;
import androidx.core.view.WindowInsetsCompat;
import androidx.core.view.WindowInsetsControllerCompat;

import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Locale;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Starts the Rust engine (libkept.so) and hosts its local-only web UI
 * with edge-to-edge insets, FileProvider actions, Back handling, and Play Billing.
 */
public class MainActivity extends Activity implements BillingManager.Listener {
    private static final int ACCESS_REQUEST = 1;
    private static final Pattern KEPT_URL =
            Pattern.compile("http://127\\.0\\.0\\.1:\\d+");

    private final String token = UUID.randomUUID().toString();
    private final ExecutorService executor = Executors.newSingleThreadExecutor();
    private final StringBuilder log = new StringBuilder();

    private View rootContainer;
    private WebView web;
    private View gate;
    private TextView status;
    private Button allow;
    private Button sample;
    private Process kept;
    private BillingManager billing;
    private int generation;
    private boolean awaitingAccess;
    private boolean demoMode;
    private String loaded;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_main);
        rootContainer = findViewById(R.id.root_container);
        web = findViewById(R.id.web);
        gate = findViewById(R.id.gate);
        status = findViewById(R.id.status);
        allow = findViewById(R.id.allow);
        sample = findViewById(R.id.sample);

        applyInsets();
        billing = new BillingManager(this, this);
        prepareWeb();
        allow.setOnClickListener(view -> requestAccess());
        sample.setOnClickListener(view -> startSample());
        if (canReadShared()) {
            startShared();
        }
    }

    private void applyInsets() {
        ViewCompat.setOnApplyWindowInsetsListener(rootContainer, (view, windowInsets) -> {
            Insets bars = windowInsets.getInsets(
                    WindowInsetsCompat.Type.systemBars() | WindowInsetsCompat.Type.ime());
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom);
            return windowInsets;
        });
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (awaitingAccess && canReadShared()) {
            awaitingAccess = false;
            startShared();
        }
        if (billing != null) {
            billing.queryActivePurchases();
        }
    }

    @Override
    protected void onDestroy() {
        stopEngine();
        if (billing != null) {
            billing.destroy();
            billing = null;
        }
        executor.shutdownNow();
        super.onDestroy();
    }

    @Override
    public void onProStateChanged() {
        runOnUiThread(() -> {
            if (web != null && web.getVisibility() == View.VISIBLE) {
                web.evaluateJavascript(
                        "window.onKeptProChanged && window.onKeptProChanged();", null);
            }
        });
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onBackPressed() {
        if (web.getVisibility() == View.VISIBLE) {
            web.evaluateJavascript(
                    "(function(){return window.__keptBack?window.__keptBack():false;})()",
                    value -> {
                        if (!"true".equals(value)) {
                            runOnUiThread(MainActivity.super::onBackPressed);
                        }
                    });
            return;
        }
        super.onBackPressed();
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(requestCode, permissions, results);
        if (requestCode != ACCESS_REQUEST) {
            return;
        }
        if (canReadShared()) {
            startShared();
        } else {
            status.setText(R.string.access_denied);
        }
    }

    private void prepareWeb() {
        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        web.setBackgroundColor(getColor(R.color.background));
        web.addJavascriptInterface(new KeptBridge(), "KeptAndroid");
        web.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                return !isLoopback(request.getUrl());
            }

            @Override
            public WebResourceResponse shouldInterceptRequest(
                    WebView view, WebResourceRequest request) {
                if (!isLoopback(request.getUrl())) {
                    return new WebResourceResponse(
                            "text/plain",
                            "utf-8",
                            403,
                            "Forbidden",
                            null,
                            new ByteArrayInputStream(new byte[0]));
                }
                return super.shouldInterceptRequest(view, request);
            }
        });
    }

    private boolean isLoopback(Uri uri) {
        if (uri == null) {
            return false;
        }
        String host = uri.getHost();
        return "127.0.0.1".equals(host) || "localhost".equals(host);
    }

    private void requestAccess() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            awaitingAccess = true;
            try {
                Intent intent = new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION);
                intent.setData(Uri.parse("package:" + getPackageName()));
                startActivity(intent);
            } catch (ActivityNotFoundException error) {
                startActivity(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION));
            }
            return;
        }
        requestPermissions(
                new String[] {
                    Manifest.permission.READ_EXTERNAL_STORAGE,
                    Manifest.permission.WRITE_EXTERNAL_STORAGE
                },
                ACCESS_REQUEST);
    }

    private boolean canReadShared() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            return Environment.isExternalStorageManager();
        }
        return checkSelfPermission(Manifest.permission.READ_EXTERNAL_STORAGE)
                        == PackageManager.PERMISSION_GRANTED
                && checkSelfPermission(Manifest.permission.WRITE_EXTERNAL_STORAGE)
                        == PackageManager.PERMISSION_GRANTED;
    }

    private void startSample() {
        awaitingAccess = false;
        demoMode = true;
        startEngine(Arrays.asList("--demo"));
    }

    private void startShared() {
        File root = sharedRoot();
        if (!root.isDirectory()) {
            status.setText(R.string.storage_missing);
            return;
        }
        File trash = new File(appStorage(), "trash");
        if (!trash.isDirectory() && !trash.mkdirs()) {
            status.setText(R.string.stopped);
            return;
        }
        demoMode = false;
        startEngine(Arrays.asList("--data", trash.getAbsolutePath(), root.getAbsolutePath()));
    }

    private File sharedRoot() {
        File storage = Environment.getExternalStorageDirectory();
        if (storage != null && storage.isDirectory()) {
            return storage;
        }
        return new File("/storage/emulated/0");
    }

    /**
     * Trash has to sit on shared storage so moves stay atomic on the same volume.
     */
    private File appStorage() {
        File external = getExternalFilesDir(null);
        if (external != null) {
            return external;
        }
        return getFilesDir();
    }

    private void startEngine(List<String> args) {
        File bin = new File(getApplicationInfo().nativeLibraryDir, "libkept.so");
        if (!bin.isFile()) {
            showFailure(getString(R.string.binary_missing));
            return;
        }
        if (!bin.canExecute()) {
            bin.setExecutable(true, false);
        }
        stopEngine();
        int gen = generation;
        status.setText(R.string.starting);
        allow.setEnabled(false);
        sample.setEnabled(false);
        List<String> command = new ArrayList<>();
        command.add(bin.getAbsolutePath());
        command.add("--no-open");
        command.add("--port");
        command.add("0");
        command.addAll(args);
        ProcessBuilder builder = new ProcessBuilder(command);
        builder.environment().put("KEPT_TOKEN", token);
        builder.environment().put("HOME", getFilesDir().getAbsolutePath());
        builder.environment().put("TMPDIR", getCacheDir().getAbsolutePath());
        builder.redirectErrorStream(true);
        try {
            kept = builder.start();
        } catch (IOException error) {
            showFailure(error.getMessage() == null ? getString(R.string.stopped) : error.getMessage());
            return;
        }
        Process process = kept;
        executor.execute(() -> readEngine(process, gen));
    }

    private void readEngine(Process process, int gen) {
        String failure = null;
        try (BufferedReader reader =
                new BufferedReader(new InputStreamReader(process.getInputStream()))) {
            String line;
            while ((line = reader.readLine()) != null) {
                if (gen != generation) {
                    return;
                }
                synchronized (log) {
                    if (log.length() < 4000) {
                        log.append(line).append('\n');
                    }
                }
                Matcher match = KEPT_URL.matcher(line);
                if (match.find()) {
                    String url = match.group();
                    runOnUiThread(() -> {
                        if (gen == generation) {
                            showWeb(url);
                        }
                    });
                }
            }
        } catch (IOException error) {
            failure = error.getMessage();
        }
        if (gen != generation) {
            return;
        }
        int exit = -1;
        try {
            exit = process.waitFor();
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            return;
        }
        if (gen != generation) {
            return;
        }
        String detail = failure == null ? "" : "\n" + failure;
        String text;
        synchronized (log) {
            text = getString(R.string.stopped) + " (" + exit + ")" + detail + "\n" + log;
        }
        String shown = text;
        runOnUiThread(() -> {
            if (gen == generation && web.getVisibility() != View.VISIBLE) {
                showFailure(shown);
            }
        });
    }

    private void showWeb(String base) {
        gate.setVisibility(View.GONE);
        web.setVisibility(View.VISIBLE);
        String url = base + "/?token=" + token;
        if (!url.equals(loaded)) {
            loaded = url;
            web.loadUrl(url);
        }
    }

    private void showFailure(String text) {
        web.setVisibility(View.GONE);
        gate.setVisibility(View.VISIBLE);
        allow.setEnabled(true);
        sample.setEnabled(true);
        status.setText(text);
    }

    private void stopEngine() {
        generation++;
        loaded = null;
        synchronized (log) {
            log.setLength(0);
        }
        Process process = kept;
        kept = null;
        if (process != null) {
            process.destroy();
        }
    }

    private File resolveAllowedFile(String path) {
        if (path == null || path.isEmpty()) {
            return null;
        }
        try {
            File target = new File(path).getCanonicalFile();
            if (!target.isFile()) {
                return null;
            }
            String targetPath = target.getPath();
            String shared = sharedRoot().getCanonicalPath();
            String cache = getCacheDir().getCanonicalPath();
            String ext = appStorage().getCanonicalPath();
            if (targetPath.startsWith(shared)
                    || targetPath.startsWith(cache)
                    || targetPath.startsWith(ext)) {
                return target;
            }
        } catch (IOException ignored) {}
        return null;
    }

    private String mimeTypeFor(File file) {
        String name = file.getName();
        int dot = name.lastIndexOf('.');
        if (dot >= 0 && dot < name.length() - 1) {
            String ext = name.substring(dot + 1).toLowerCase(Locale.US);
            String mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext);
            if (mime != null && !mime.isEmpty()) {
                return mime;
            }
        }
        return "*/*";
    }

    private void launchFileIntent(String path, boolean share) {
        File file = resolveAllowedFile(path);
        if (file == null) {
            Toast.makeText(this, R.string.file_missing, Toast.LENGTH_SHORT).show();
            return;
        }
        try {
            Uri uri = FileProvider.getUriForFile(
                    this, getPackageName() + ".fileprovider", file);
            String mime = mimeTypeFor(file);
            Intent intent;
            if (share) {
                intent = new Intent(Intent.ACTION_SEND);
                intent.setType(mime);
                intent.putExtra(Intent.EXTRA_STREAM, uri);
                intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
                startActivity(Intent.createChooser(intent, file.getName()));
            } else {
                intent = new Intent(Intent.ACTION_VIEW);
                intent.setDataAndType(uri, mime);
                intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
                startActivity(intent);
            }
        } catch (ActivityNotFoundException | IllegalArgumentException error) {
            Toast.makeText(this, R.string.file_open_error, Toast.LENGTH_SHORT).show();
        }
    }

    @SuppressWarnings("deprecation")
    private void applyThemeBars(boolean isDark) {
        Window window = getWindow();
        int bg = isDark ? Color.parseColor("#0B1211") : Color.parseColor("#F5F8F7");
        int nav = isDark ? Color.parseColor("#131E1C") : Color.parseColor("#FFFFFF");
        window.setStatusBarColor(bg);
        window.setNavigationBarColor(nav);
        WindowInsetsControllerCompat controller =
                WindowCompat.getInsetsController(window, window.getDecorView());
        if (controller != null) {
            controller.setAppearanceLightStatusBars(!isDark);
            controller.setAppearanceLightNavigationBars(!isDark);
        }
        rootContainer.setBackgroundColor(bg);
        web.setBackgroundColor(bg);
    }

    public class KeptBridge {
        @JavascriptInterface
        public boolean isAndroid() {
            return true;
        }

        @JavascriptInterface
        public boolean isDemoMode() {
            return demoMode;
        }

        @JavascriptInterface
        public boolean hasStorageAccess() {
            return canReadShared();
        }

        @JavascriptInterface
        public void requestStorageAccess() {
            runOnUiThread(() -> {
                if (canReadShared()) {
                    startShared();
                } else {
                    requestAccess();
                }
            });
        }

        @JavascriptInterface
        public void openSampleMode() {
            runOnUiThread(MainActivity.this::startSample);
        }

        @JavascriptInterface
        public void openSharedMode() {
            runOnUiThread(() -> {
                if (canReadShared()) {
                    startShared();
                } else {
                    requestAccess();
                }
            });
        }

        @JavascriptInterface
        public void openFile(String path) {
            runOnUiThread(() -> launchFileIntent(path, false));
        }

        @JavascriptInterface
        public void shareFile(String path) {
            runOnUiThread(() -> launchFileIntent(path, true));
        }

        @JavascriptInterface
        public void shareText(String title, String text) {
            runOnUiThread(() -> {
                Intent intent = new Intent(Intent.ACTION_SEND);
                intent.setType("application/json");
                intent.putExtra(Intent.EXTRA_SUBJECT, title);
                intent.putExtra(Intent.EXTRA_TEXT, text);
                try {
                    startActivity(Intent.createChooser(intent, title));
                } catch (ActivityNotFoundException ignored) {
                    Toast.makeText(MainActivity.this, R.string.file_open_error, Toast.LENGTH_SHORT)
                            .show();
                }
            });
        }

        @JavascriptInterface
        public String getProStatus() {
            return billing != null ? billing.getStatusJson() : "{\"isPro\":false}";
        }

        @JavascriptInterface
        public String purchasePro(String sku) {
            if (billing == null) {
                return "Billing isn't ready yet.";
            }
            return billing.launchPurchase(MainActivity.this, sku);
        }

        @JavascriptInterface
        public void restorePurchases() {
            if (billing != null) {
                billing.queryActivePurchases();
            }
        }

        @JavascriptInterface
        public void setPreviewPro(boolean enabled) {
            if (billing != null) {
                billing.setPreviewPro(enabled);
            }
        }

        @JavascriptInterface
        public void setThemeColors(boolean isDark) {
            runOnUiThread(() -> applyThemeBars(isDark));
        }
    }
}
