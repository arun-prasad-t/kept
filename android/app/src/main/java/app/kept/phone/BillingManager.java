package app.kept.phone;

import android.app.Activity;
import android.content.Context;
import android.content.SharedPreferences;

import com.android.billingclient.api.AcknowledgePurchaseParams;
import com.android.billingclient.api.BillingClient;
import com.android.billingclient.api.BillingClientStateListener;
import com.android.billingclient.api.BillingFlowParams;
import com.android.billingclient.api.BillingResult;
import com.android.billingclient.api.PendingPurchasesParams;
import com.android.billingclient.api.ProductDetails;
import com.android.billingclient.api.Purchase;
import com.android.billingclient.api.PurchasesUpdatedListener;
import com.android.billingclient.api.QueryProductDetailsParams;
import com.android.billingclient.api.QueryPurchasesParams;

import org.json.JSONException;
import org.json.JSONObject;

import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

/**
 * Manages Kept Pro entitlement via Google Play Billing v7, with a safe
 * Preview Pro toggle for sideload builds where Play Billing is unavailable.
 */
public class BillingManager implements PurchasesUpdatedListener {
    public static final String SKU_LIFETIME = "kept_pro_lifetime";
    public static final String SKU_YEARLY = "kept_pro_yearly";

    private static final String PREFS = "kept_prefs";
    private static final String KEY_OWNED = "pro_owned";
    private static final String KEY_SOURCE = "pro_source";
    private static final String KEY_PREVIEW = "pro_preview";

    public interface Listener {
        void onProStateChanged();
    }

    private final Context context;
    private final SharedPreferences prefs;
    private final Listener listener;
    private final Map<String, ProductDetails> products = new HashMap<>();
    private BillingClient client;
    private volatile boolean billingReady;
    private volatile String lifetimePrice = "₹249 / $4.99";
    private volatile String yearlyPrice = "₹149 / $1.99";

    public BillingManager(Context context, Listener listener) {
        this.context = context.getApplicationContext();
        this.prefs = this.context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
        this.listener = listener;
        connect();
    }

    private void connect() {
        try {
            PendingPurchasesParams pending = PendingPurchasesParams.newBuilder()
                    .enableOneTimeProducts()
                    .build();
            client = BillingClient.newBuilder(context)
                    .setListener(this)
                    .enablePendingPurchases(pending)
                    .build();
            client.startConnection(new BillingClientStateListener() {
                @Override
                public void onBillingSetupFinished(BillingResult result) {
                    if (result.getResponseCode() == BillingClient.BillingResponseCode.OK) {
                        billingReady = true;
                        queryProducts();
                        queryActivePurchases();
                    } else {
                        billingReady = false;
                    }
                    listener.onProStateChanged();
                }

                @Override
                public void onBillingServiceDisconnected() {
                    billingReady = false;
                    listener.onProStateChanged();
                }
            });
        } catch (RuntimeException ignored) {
            billingReady = false;
        }
    }

    private void queryProducts() {
        if (client == null || !billingReady) {
            return;
        }
        QueryProductDetailsParams inappParams = QueryProductDetailsParams.newBuilder()
                .setProductList(Collections.singletonList(
                        QueryProductDetailsParams.Product.newBuilder()
                                .setProductId(SKU_LIFETIME)
                                .setProductType(BillingClient.ProductType.INAPP)
                                .build()))
                .build();
        client.queryProductDetailsAsync(inappParams, (result, list) -> {
            if (result.getResponseCode() == BillingClient.BillingResponseCode.OK && list != null) {
                for (ProductDetails details : list) {
                    products.put(details.getProductId(), details);
                    ProductDetails.OneTimePurchaseOfferDetails offer =
                            details.getOneTimePurchaseOfferDetails();
                    if (offer != null && offer.getFormattedPrice() != null) {
                        lifetimePrice = offer.getFormattedPrice();
                    }
                }
                listener.onProStateChanged();
            }
        });

        QueryProductDetailsParams subsParams = QueryProductDetailsParams.newBuilder()
                .setProductList(Collections.singletonList(
                        QueryProductDetailsParams.Product.newBuilder()
                                .setProductId(SKU_YEARLY)
                                .setProductType(BillingClient.ProductType.SUBS)
                                .build()))
                .build();
        client.queryProductDetailsAsync(subsParams, (result, list) -> {
            if (result.getResponseCode() == BillingClient.BillingResponseCode.OK && list != null) {
                for (ProductDetails details : list) {
                    products.put(details.getProductId(), details);
                    List<ProductDetails.SubscriptionOfferDetails> offers =
                            details.getSubscriptionOfferDetails();
                    if (offers != null && !offers.isEmpty()) {
                        List<ProductDetails.PricingPhase> phases =
                                offers.get(0).getPricingPhases().getPricingPhaseList();
                        if (!phases.isEmpty() && phases.get(0).getFormattedPrice() != null) {
                            yearlyPrice = phases.get(0).getFormattedPrice();
                        }
                    }
                }
                listener.onProStateChanged();
            }
        });
    }

    public void queryActivePurchases() {
        if (client == null || !billingReady) {
            return;
        }
        client.queryPurchasesAsync(
                QueryPurchasesParams.newBuilder()
                        .setProductType(BillingClient.ProductType.INAPP)
                        .build(),
                (result, purchases) -> {
                    if (result.getResponseCode() == BillingClient.BillingResponseCode.OK) {
                        handlePurchases(purchases, SKU_LIFETIME);
                    }
                });
        client.queryPurchasesAsync(
                QueryPurchasesParams.newBuilder()
                        .setProductType(BillingClient.ProductType.SUBS)
                        .build(),
                (result, purchases) -> {
                    if (result.getResponseCode() == BillingClient.BillingResponseCode.OK) {
                        handlePurchases(purchases, SKU_YEARLY);
                    }
                });
    }

    private void handlePurchases(List<Purchase> purchases, String fallbackSource) {
        if (purchases == null) {
            return;
        }
        boolean foundOwned = false;
        String source = fallbackSource;
        for (Purchase purchase : purchases) {
            if (purchase.getPurchaseState() == Purchase.PurchaseState.PURCHASED) {
                foundOwned = true;
                if (!purchase.getProducts().isEmpty()) {
                    source = purchase.getProducts().get(0);
                }
                if (!purchase.isAcknowledged() && client != null) {
                    AcknowledgePurchaseParams params = AcknowledgePurchaseParams.newBuilder()
                            .setPurchaseToken(purchase.getPurchaseToken())
                            .build();
                    client.acknowledgePurchase(params, r -> {});
                }
            }
        }
        if (foundOwned) {
            prefs.edit()
                    .putBoolean(KEY_OWNED, true)
                    .putString(KEY_SOURCE, source)
                    .apply();
            listener.onProStateChanged();
        }
    }

    @Override
    public void onPurchasesUpdated(BillingResult result, List<Purchase> purchases) {
        if (result.getResponseCode() == BillingClient.BillingResponseCode.OK && purchases != null) {
            handlePurchases(purchases, "play");
        }
    }

    public String launchPurchase(Activity activity, String sku) {
        if (!billingReady || client == null) {
            return "Google Play Billing is available once installed from Google Play. Use Preview Mode to test Pro features.";
        }
        ProductDetails details = products.get(sku);
        if (details == null) {
            return "Product details are still loading from Google Play. Try again in a moment.";
        }
        BillingFlowParams.ProductDetailsParams.Builder productParams =
                BillingFlowParams.ProductDetailsParams.newBuilder().setProductDetails(details);
        if (BillingClient.ProductType.SUBS.equals(details.getProductType())) {
            List<ProductDetails.SubscriptionOfferDetails> offers =
                    details.getSubscriptionOfferDetails();
            if (offers == null || offers.isEmpty()) {
                return "No subscription offer is active for this item yet.";
            }
            productParams.setOfferToken(offers.get(0).getOfferToken());
        }
        List<BillingFlowParams.ProductDetailsParams> list = new ArrayList<>();
        list.add(productParams.build());
        BillingFlowParams params = BillingFlowParams.newBuilder()
                .setProductDetailsParamsList(list)
                .build();
        activity.runOnUiThread(() -> {
            BillingClient current = client;
            if (current != null) {
                current.launchBillingFlow(activity, params);
            }
        });
        return "";
    }

    public void setPreviewPro(boolean enabled) {
        prefs.edit().putBoolean(KEY_PREVIEW, enabled).apply();
        listener.onProStateChanged();
    }

    public String getStatusJson() {
        boolean owned = prefs.getBoolean(KEY_OWNED, false);
        boolean preview = prefs.getBoolean(KEY_PREVIEW, false);
        boolean isPro = owned || (!billingReady && preview);
        String source = owned ? prefs.getString(KEY_SOURCE, "play") : (isPro ? "preview" : "free");
        JSONObject obj = new JSONObject();
        try {
            obj.put("isPro", isPro);
            obj.put("source", source);
            obj.put("billingReady", billingReady);
            obj.put("lifetimePrice", lifetimePrice);
            obj.put("yearlyPrice", yearlyPrice);
            obj.put("canPreviewPro", !billingReady && !owned);
        } catch (JSONException ignored) {}
        return obj.toString();
    }

    public void destroy() {
        if (client != null) {
            try {
                client.endConnection();
            } catch (RuntimeException ignored) {}
            client = null;
        }
    }
}
