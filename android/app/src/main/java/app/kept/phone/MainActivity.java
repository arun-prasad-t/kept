package app.kept.phone;

import android.Manifest;
import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.graphics.Color;
import android.media.MediaMetadataRetriever;
import android.media.MediaScannerConnection;
import android.media.ThumbnailUtils;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.provider.MediaStore;
import android.provider.Settings;
import android.util.LruCache;
import android.util.Size;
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

import org.json.JSONArray;
import org.json.JSONException;

import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Semaphore;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Starts the Rust engine (libkept.so) and hosts its local-only web UI
 * with same-volume .kept-trash, hardware thumbnails, FileProvider actions,
 * edge-to-edge insets, Back handling, and Play Billing.
 */
public class MainActivity extends Activity implements BillingManager.Listener {
    private static final int ACCESS_REQUEST = 1;
    private static final int THUMB_PX = 240;
    private static final Pattern KEPT_URL =
            Pattern.compile("http://127\\.0\\.0\\.1:\\d+");

    private final String token = UUID.randomUUID().toString();
    private final ExecutorService executor = Executors.newSingleThreadExecutor();
    private final StringBuilder log = new StringBuilder();
    private final Semaphore thumbPermits = new Semaphore(3);
    private final LruCache<String, byte[]> thumbCache = new LruCache<String, byte[]>(16 * 1024 * 1024) {
        @Override
        protected int sizeOf(String key, byte[] value) {
            return value.length;
        }
    };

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
        thumbCache.evictAll();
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
        settings.setMediaPlaybackRequiresUserGesture(false);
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
                Uri uri = request.getUrl();
                if (!isLoopback(uri)) {
                    return new WebResourceResponse(
                            "text/plain",
                            "utf-8",
                            403,
                            "Forbidden",
                            null,
                            new ByteArrayInputStream(new byte[0]));
                }
                if ("/native/thumb".equals(uri.getPath())) {
                    return serveNativeThumb(uri.getQueryParameter("path"));
                }
                return super.shouldInterceptRequest(view, request);
            }
        });
    }

    private WebResourceResponse serveNativeThumb(String path) {
        File file = resolveAllowedFile(path);
        if (file == null) {
            return notFound();
        }
        String cacheKey = file.getAbsolutePath() + ":" + file.lastModified();
        byte[] bytes = thumbCache.get(cacheKey);
        if (bytes == null) {
            if (file.length() == 0L) {
                return notFound();
            }
            boolean acquired = false;
            try {
                thumbPermits.acquire();
                acquired = true;
                bytes = thumbCache.get(cacheKey);
                if (bytes == null) {
                    bytes = decodeThumbnailJpeg(file);
                    if (bytes != null) {
                        thumbCache.put(cacheKey, bytes);
                    }
                }
            } catch (InterruptedException ignored) {
                Thread.currentThread().interrupt();
                return notFound();
            } finally {
                if (acquired) {
                    thumbPermits.release();
                }
            }
        }
        if (bytes == null) {
            return notFound();
        }
        Map<String, String> headers = new HashMap<>();
        headers.put("Cache-Control", "private, max-age=300");
        headers.put("X-Content-Type-Options", "nosniff");
        return new WebResourceResponse(
                "image/jpeg",
                null,
                200,
                "OK",
                headers,
                new ByteArrayInputStream(bytes));
    }

    private WebResourceResponse notFound() {
        return new WebResourceResponse(
                "text/plain",
                "utf-8",
                404,
                "Not Found",
                null,
                new ByteArrayInputStream(new byte[0]));
    }

    private byte[] decodeThumbnailJpeg(File file) {
        String ext = extensionOf(file);
        Bitmap bitmap = null;
        try {
            if (isVideoExt(ext)) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    bitmap = ThumbnailUtils.createVideoThumbnail(
                            file, new Size(THUMB_PX, THUMB_PX), null);
                } else {
                    MediaMetadataRetriever retriever = new MediaMetadataRetriever();
                    try {
                        retriever.setDataSource(file.getAbsolutePath());
                        bitmap = retriever.getFrameAtTime(500_000L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC);
                    } finally {
                        try {
                            retriever.release();
                        } catch (IOException | RuntimeException ignored) {}
                    }
                    if (bitmap == null) {
                        @SuppressWarnings("deprecation")
                        Bitmap legacy = ThumbnailUtils.createVideoThumbnail(
                                file.getAbsolutePath(), MediaStore.Images.Thumbnails.MINI_KIND);
                        bitmap = legacy;
                    }
                }
            } else if (isImageExt(ext)) {
                BitmapFactory.Options opts = new BitmapFactory.Options();
                opts.inJustDecodeBounds = true;
                BitmapFactory.decodeFile(file.getAbsolutePath(), opts);
                if (opts.outWidth <= 0 || opts.outHeight <= 0) {
                    return null;
                }
                int sample = 1;
                int maxDim = Math.max(opts.outWidth, opts.outHeight);
                while (maxDim / sample > THUMB_PX * 2) {
                    sample *= 2;
                }
                opts.inJustDecodeBounds = false;
                opts.inSampleSize = sample;
                opts.inPreferredConfig = Bitmap.Config.RGB_565;
                bitmap = BitmapFactory.decodeFile(file.getAbsolutePath(), opts);
            } else {
                return null;
            }
            if (bitmap == null) {
                return null;
            }
            ByteArrayOutputStream out = new ByteArrayOutputStream(8192);
            bitmap.compress(Bitmap.CompressFormat.JPEG, 76, out);
            return out.toByteArray();
        } catch (IOException | RuntimeException | OutOfMemoryError ignored) {
            return null;
        } finally {
            if (bitmap != null && !bitmap.isRecycled()) {
                bitmap.recycle();
            }
        }
    }

    private String extensionOf(File file) {
        String name = file.getName();
        int dot = name.lastIndexOf('.');
        if (dot >= 0 && dot < name.length() - 1) {
            return name.substring(dot + 1).toLowerCase(Locale.US);
        }
        return "";
    }

    private boolean isVideoExt(String ext) {
        return "mp4".equals(ext) || "m4v".equals(ext) || "webm".equals(ext)
                || "3gp".equals(ext) || "mov".equals(ext) || "mkv".equals(ext)
                || "avi".equals(ext);
    }

    private boolean isImageExt(String ext) {
        return "jpg".equals(ext) || "jpeg".equals(ext) || "png".equals(ext)
                || "webp".equals(ext) || "gif".equals(ext) || "bmp".equals(ext)
                || "heic".equals(ext) || "heif".equals(ext);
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
        // Keep Trash on the primary shared storage volume (/storage/emulated/0/.kept-trash)
        // so Android 11–16 FUSE allows fast atomic renames without Android/data restrictions.
        File trash = ensureTrashDir(root);
        if (trash == null) {
            status.setText(R.string.stopped);
            return;
        }
        demoMode = false;
        startEngine(Arrays.asList("--data", trash.getAbsolutePath(), root.getAbsolutePath()));
    }

    private File ensureTrashDir(File root) {
        File primary = new File(root, ".kept-trash");
        if ((primary.isDirectory() || primary.mkdirs()) && primary.canWrite()) {
            File nomedia = new File(primary, ".nomedia");
            if (!nomedia.exists()) {
                try {
                    nomedia.createNewFile();
                } catch (IOException ignored) {}
            }
            return primary;
        }
        File fallback = new File(appStorage(), "trash");
        if (fallback.isDirectory() || fallback.mkdirs()) {
            return fallback;
        }
        return null;
    }

    private File sharedRoot() {
        File storage = Environment.getExternalStorageDirectory();
        if (storage != null && storage.isDirectory()) {
            return storage;
        }
        return new File("/storage/emulated/0");
    }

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
        String ext = extensionOf(file);
        if (!ext.isEmpty()) {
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
        public void notifyMediaChanged(String pathsJson) {
            if (pathsJson == null || pathsJson.isEmpty()) {
                return;
            }
            try {
                JSONArray array = new JSONArray(pathsJson);
                if (array.length() == 0) {
                    return;
                }
                String[] paths = new String[array.length()];
                for (int i = 0; i < array.length(); i++) {
                    paths[i] = array.getString(i);
                }
                MediaScannerConnection.scanFile(getApplicationContext(), paths, null, null);
            } catch (JSONException ignored) {}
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
