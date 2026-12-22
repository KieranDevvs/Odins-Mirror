package io.github.kierandevvs.odinsmirror;

import android.app.DownloadManager;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.ContentProvider;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.os.ParcelFileDescriptor;
import android.provider.MediaStore;
import android.provider.OpenableColumns;
import android.util.Log;
import android.webkit.MimeTypeMap;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.util.List;

/**
 * The clipboard and files, for src/clip.rs. It's also what lets another app read the one picture that this app put on
 * the clipboard.
 */
public class Files extends ContentProvider {
    private static final String AUTHORITY = "io.github.kierandevvs.odinsmirror.copied";
    /** Marks what came from the other side: it isn't offered back. */
    private static final String THEIRS = "Odin's Mirror";
    /** Bigger pictures aren't read. */
    private static final int MOST_PIXELS = 100_000_000;

    /** When what's on the clipboard was put there, last time we looked. */
    private static long seen;

    /** Where things are kept while they're passed on. */
    static File cache() {
        return new File(Phone.app.getCacheDir(), "passing");
    }

    /** Nothing from before is of use. */
    static void begin() {
        delete(cache());
        cache().mkdirs();
    }

    private static void delete(File f) {
        File[] in = f.listFiles();
        if (in != null) for (File x : in) delete(x);
        f.delete();
    }

    // ------------------------------------------------------------ clipboard

    static void copy(String text, boolean ours) {
        clipboard().setPrimaryClip(ClipData.newPlainText(ours ? "Copied" : THEIRS, text));
    }

    static void copyImage(String path) {
        Uri at = new Uri.Builder().scheme("content").authority(AUTHORITY).appendPath(new File(path).getName()).build();
        clipboard().setPrimaryClip(new ClipData(THEIRS, new String[] {"image/png"}, new ClipData.Item(at)));
    }

    private static ClipboardManager clipboard() {
        return Phone.app.getSystemService(ClipboardManager.class);
    }

    /** What's been copied since the last call; see Do::Copied. Only what's new is read: Android tells people of that. */
    static synchronized String copied(boolean skip) throws IOException {
        ClipDescription about = clipboard().getPrimaryClipDescription();
        // None, or the app isn't in front.
        if (about == null) return "";
        long when = about.getTimestamp();
        if (when == seen) return "";
        seen = when;
        if (skip || THEIRS.contentEquals(about.getLabel() == null ? "" : about.getLabel())) return "";
        ClipData clip = clipboard().getPrimaryClip();
        if (clip == null || clip.getItemCount() == 0) return "";
        ClipData.Item item = clip.getItemAt(0);
        if (item.getUri() != null && about.hasMimeType("image/*")) return image(item.getUri());
        CharSequence text = item.getText() != null ? item.getText() : item.getUri() == null ? item.coerceToText(Phone.app) : null;
        return text == null ? "" : "text\n" + text;
    }

    private static String image(Uri at) throws IOException {
        ContentResolver r = Phone.app.getContentResolver();
        BitmapFactory.Options size = new BitmapFactory.Options();
        size.inJustDecodeBounds = true;
        try (InputStream in = r.openInputStream(at)) {
            BitmapFactory.decodeStream(in, null, size);
        }
        if (size.outWidth <= 0 || (long) size.outWidth * size.outHeight > MOST_PIXELS) return "";
        File out = new File(cache(), "copy.png");
        try (InputStream in = r.openInputStream(at); OutputStream o = new FileOutputStream(out)) {
            if ("image/png".equals(size.outMimeType)) {
                pour(in, o);
            } else {
                Bitmap b = BitmapFactory.decodeStream(in);
                if (b == null) return "";
                b.compress(Bitmap.CompressFormat.PNG, 100, o);
                b.recycle();
            }
        }
        return "image\n" + out;
    }

    // -------------------------------------------------------- files to send

    static Intent choose() {
        return new Intent(Intent.ACTION_GET_CONTENT).setType("*/*").addCategory(Intent.CATEGORY_OPENABLE)
                .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
    }

    /** The answer to that. Reads them on a thread of its own: what's chosen can only be read for now. */
    static void chosen(Intent data) {
        ClipData many = data == null ? null : data.getClipData();
        Uri one = data == null ? null : data.getData();
        if (many == null && one == null) {
            Phone.picked(0, "");
            return;
        }
        Phone.picked(1, "");
        new Thread(() -> {
            try {
                File dir = new File(cache(), "sent" + System.nanoTime());
                dir.mkdirs();
                StringBuilder paths = new StringBuilder();
                int n = many == null ? 1 : many.getItemCount();
                for (int i = 0; i < n; i++) paths.append(read(many == null ? one : many.getItemAt(i).getUri(), dir)).append('\n');
                Phone.picked(2, paths.toString());
            } catch (Throwable t) {
                Log.w(Phone.TAG, "files to send", t);
                Phone.picked(3, t.getMessage() == null ? "Android didn't hand them over." : t.getMessage());
            }
        }).start();
    }

    private static File read(Uri at, File dir) throws IOException {
        String name = "file";
        try (Cursor c = Phone.app.getContentResolver().query(at, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) name = c.getString(0);
        }
        // The names Windows takes too.
        name = name.replaceAll("[\\p{Cntrl}\\\\/:*?\"<>|]", "_").replaceAll("[. ]+$", "");
        if (name.isEmpty()) name = "file";
        int dot = name.lastIndexOf('.');
        String stem = dot > 0 ? name.substring(0, dot) : name, end = dot > 0 ? name.substring(dot) : "";
        File out = new File(dir, name);
        for (int n = 2; out.exists(); n++) out = new File(dir, stem + " (" + n + ")" + end);
        try (InputStream in = Phone.app.getContentResolver().openInputStream(at); OutputStream o = new FileOutputStream(out)) {
            if (in == null) throw new IOException("Android didn't hand over " + name + ".");
            pour(in, o);
        }
        return out;
    }

    private static void pour(InputStream in, OutputStream out) throws IOException {
        byte[] b = new byte[1 << 18];
        for (int n; (n = in.read(b)) > 0; ) out.write(b, 0, n);
    }

    // -------------------------------------------------------- files to save

    static boolean canSave() {
        return Build.VERSION.SDK_INT >= 29;
    }

    /** See Do::Create. Hidden from other apps until it's kept. */
    static String create(String path) throws IOException {
        if (!canSave()) return "";
        int cut = path.lastIndexOf('/');
        String name = path.substring(cut + 1);
        String type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substring(name.lastIndexOf('.') + 1).toLowerCase(java.util.Locale.ROOT));
        ContentValues v = new ContentValues();
        v.put(MediaStore.Downloads.DISPLAY_NAME, name);
        v.put(MediaStore.Downloads.MIME_TYPE, type == null ? "application/octet-stream" : type);
        v.put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + (cut > 0 ? "/" + path.substring(0, cut) : ""));
        v.put(MediaStore.Downloads.IS_PENDING, 1);
        ContentResolver r = Phone.app.getContentResolver();
        Uri at = r.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, v);
        if (at == null) return "";
        ParcelFileDescriptor f = r.openFileDescriptor(at, "w");
        if (f == null) return "";
        return f.detachFd() + "\n" + at;
    }

    static String finish(String at, boolean keep) {
        ContentResolver r = Phone.app.getContentResolver();
        if (!keep) {
            r.delete(Uri.parse(at), null, null);
            return "";
        }
        ContentValues v = new ContentValues();
        v.put(MediaStore.Downloads.IS_PENDING, 0);
        return r.update(Uri.parse(at), v, null, null) > 0 ? "ok" : "";
    }

    static void showDownloads() {
        Phone.app.startActivity(new Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }

    // ------------------------------------------- the picture, for other apps

    private File file(Uri at) throws FileNotFoundException {
        List<String> path = at.getPathSegments();
        if (path.size() != 1 || !path.get(0).matches("[0-9]+\\.png")) throw new FileNotFoundException();
        return new File(new File(getContext().getCacheDir(), "passing/copied"), path.get(0));
    }

    @Override
    public ParcelFileDescriptor openFile(Uri at, String mode) throws FileNotFoundException {
        if (!"r".equals(mode)) throw new FileNotFoundException();
        return ParcelFileDescriptor.open(file(at), ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override
    public Cursor query(Uri at, String[] columns, String where, String[] args, String order) {
        MatrixCursor c = new MatrixCursor(new String[] {OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE});
        try {
            File f = file(at);
            c.addRow(new Object[] {f.getName(), f.length()});
        } catch (FileNotFoundException e) {
            // No rows.
        }
        return c;
    }

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public String getType(Uri at) {
        return "image/png";
    }

    @Override
    public Uri insert(Uri at, ContentValues v) {
        return null;
    }

    @Override
    public int delete(Uri at, String where, String[] args) {
        return 0;
    }

    @Override
    public int update(Uri at, ContentValues v, String where, String[] args) {
        return 0;
    }
}
