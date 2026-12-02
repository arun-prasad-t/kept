package app.kept.phone;

import android.Manifest;
import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.Settings;
import android.view.View;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.TextView;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Starts the Rust program and shows its page. The program is packaged as
 * libkept.so because that is the only place Android will execute app code.
 */
public class MainActivity extends Activity {
    private static final int ACCESS_REQUEST = 1;
    private static final Pattern KEPT_URL =
            Pattern.compile("http://127\\.0\\.0\\.1:\\d+");

    private final String token = UUID.randomUUID().toString();
    private final ExecutorService executor = Executors.newSingleThreadExecutor();
    private final StringBuilder log = new StringBuilder();

    private WebView web;
    private View gate;
    private TextView status;
    private Button allow;
    private Button sample;
    private Process kept;
    private int generation;
    private boolean awaitingAccess;
    private String loaded;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_main);
        web = findViewById(R.id.web);
        gate = findViewById(R.id.gate);
        status = findViewById(R.id.status);
        allow = findViewById(R.id.allow);
        sample = findViewById(R.id.sample);
        prepareWeb();
        allow.setOnClickListener(view -> requestAccess());
        sample.setOnClickListener(view -> startSample());
        if (canReadShared()) {
            startShared();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (awaitingAccess && canReadShared()) {
            awaitingAccess = false;
            startShared();
        }
    }

    @Override
    protected void onDestroy() {
        stopEngine();
        executor.shutdownNow();
        super.onDestroy();
    }

    @Override
    @SuppressWarnings("deprecation")
    public void onBackPressed() {
        if (web.getVisibility() == View.VISIBLE && web.canGoBack()) {
            web.goBack();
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
        settings.setDomStorageEnabled(false);
        settings.setAllowFileAccess(false);
        settings.setAllowContentAccess(false);
        settings.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        web.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                Uri uri = request.getUrl();
                String host = uri.getHost();
                return !"127.0.0.1".equals(host) && !"localhost".equals(host);
            }
        });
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
     * Trash has to sit on shared storage. A move onto private app data
     * crosses drives, and Kept refuses that copy.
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
        Process process = kept;
        kept = null;
        if (process != null) {
            process.destroy();
        }
    }
}
