# Kept — Google Play Store Release Guide

This checklist takes Kept from a sideloadable APK to a live, monetized Google Play Store release.

## 1. Create a Play Upload Keystore

Never publish to Google Play with the repository's public sideload key (`signing/kept-android.keystore`). Generate your own private upload keystore and keep it backed up outside Git:

```bash
keytool -genkeypair -v \
  -keystore ~/kept-upload.jks \
  -alias kept-upload \
  -keyalg RSA -keysize 4096 -validity 10000
```

Create `android/keystore.properties` (never commit it):

```properties
storeFile=/absolute/path/to/kept-upload.jks
storePassword=YOUR_STORE_PASSWORD
keyAlias=kept-upload
keyPassword=YOUR_KEY_PASSWORD
```

Or pass `KEPT_STORE_FILE`, `KEPT_STORE_PASSWORD`, `KEPT_KEY_ALIAS`, and `KEPT_KEY_PASSWORD` as CI environment variables. `android/app/build.gradle.kts` automatically switches from `sideload` to `release` signing when these are present.

## 2. Build the Play App Bundle (`.aab`)

```bash
./scripts/build-android.sh --bundle
```

This outputs:
- `outputs/kept-android-arm64.apk` (for direct device testing)
- `outputs/kept-android-arm64.aab` (for Google Play Console upload)

The script compiles `libkept.so` with `-Wl,-z,max-page-size=16384` (16 KB page alignment required for Android 15/16 devices on Google Play).

## 3. Configure Google Play Billing Products

In **Play Console → Monetize → Products**, create these exact product IDs (they match `BillingManager.java`):

| Product ID | Type | Suggested Price (IN / US) |
| --- | --- | --- |
| `kept_pro_lifetime` | One-time in-app product (Non-consumable) | ₹249 / $4.99 |
| `kept_pro_yearly` | Subscription (1-year base plan) | ₹149 / $1.99 |

### Free vs. Pro Feature Split
- **Free**: Full storage scan, category breakdown, 3 cleanup piles, recursive folder sizes, live image previews, reversible Trash with undo, top 2 exact duplicate groups, up to 3 protected items, light/dark themes.
- **Kept Pro**: Unlimited exact duplicate groups + one-tap "Keep oldest / Keep newest", custom Heavy & Stale rules, unlimited protected items, JSON storage audit report export.

On sideloaded builds where Play Billing is unavailable, users can toggle **Preview Mode** inside Settings → Kept Pro to test every Pro feature. On Google Play installs (`billingReady == true`), Preview Mode automatically disappears and real Play Billing checkout activates.

## 4. All Files Access (`MANAGE_EXTERNAL_STORAGE`) Declaration

Google Play reviews `MANAGE_EXTERNAL_STORAGE` carefully. In **App Content → All files access**, select **File management** as the core functionality and emphasize:
- Kept's primary purpose is scanning, ranking, and managing user-selected files across shared storage (`/storage/emulated/0`).
- Scoped Storage cannot measure arbitrary folders, detect generated caches (`.thumbnails`, `node_modules`), or find exact byte-for-byte duplicates across Downloads, Documents, and DCIM.
- Kept displays a clear upfront disclosure before opening the system settings toggle, and offers a full Sample Folder mode so anyone can explore the app without granting access.
- Include a short 30-second screen recording showing: Gate disclosure → Grant access → Storage breakdown → Move to Trash → Restore.

## 5. Data Safety Form Answers

- **Does your app collect or share any user data?** No (0 ads, 0 analytics, 0 cloud servers).
- **Files and docs**: Processed ephemerally and locally on device only — never transmitted off device.
- **Purchase history**: Handled by Google Play Billing for Kept Pro entitlement verification.
- **Privacy Policy URL**: Host `PRIVACY.md` on GitHub Pages or your website and paste the HTTPS link into Play Console.

## 6. Store Listing Copy

- **Title**: `Kept: Calm Storage Cleaner`
- **Short description**: `Find heavy, stale & duplicate files offline. Reversible Trash. Zero ads.`
- **Key screenshots**:
  1. Cleanup Overview (Storage bar, Free space, Piles)
  2. Exact Duplicates (SHA-256 verified, Save X MB)
  3. Files Explorer (Recursive folder sizes with fill bars)
  4. File Inspector (Live photo preview + Keep Safe)
  5. Dark Mode + Settings / Custom Rules
