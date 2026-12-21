import Adw from 'gi://Adw';
import Gdk from 'gi://Gdk';
import Gio from 'gi://Gio';
import Gtk from 'gi://Gtk';
import { ExtensionPreferences } from 'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

// AdwShortcutLabel arrived in libadwaita 1.8 (GNOME 49); GtkShortcutLabel is
// the fallback for GNOME 47/48. Both expose `accelerator` and `disabled-text`.
const ShortcutLabel = Adw.ShortcutLabel ?? Gtk.ShortcutLabel;

const SETTINGS_APP_ID = 'org.transcriber.Settings.desktop';

const SHORTCUTS = [
    ['toggle-recording', 'Start or Stop Recording', 'Press once to start, again to stop'],
    ['push-to-talk-key', 'Push to Talk',            'Hold down while you speak'],
    ['cancel-recording', 'Cancel',                  'Drop the recording; only active during one'],
    ['repaste-last',     'Paste Last Text Again',   'Paste the most recent text into the focused window'],
    ['recover-last',     'Recover Last Recording',  'Transcribe a recording that was cancelled or failed'],
];

export default class TranscriberPreferences extends ExtensionPreferences {

    fillPreferencesWindow(window) {
        const settings = this.getSettings();
        const handlerIds = [];
        window.connect('close-request', () => {
            handlerIds.splice(0).forEach(id => settings.disconnect(id));
            return false;
        });

        const page = new Adw.PreferencesPage();

        const app = new Adw.PreferencesGroup();
        const open = new Adw.ActionRow({
            title: 'Transcriber Settings',
            subtitle: 'Providers, polishing, pasting, vocabulary and history',
            activatable: true,
        });
        open.add_suffix(new Gtk.Image({ icon_name: 'go-next-symbolic' }));
        open.connect('activated', () => this._openSettingsApp(window));
        app.add(open);
        page.add(app);

        const shortcuts = new Adw.PreferencesGroup({
            title: 'Keyboard Shortcuts',
            description: 'Click a shortcut to change it',
        });
        for (const [key, title, subtitle] of SHORTCUTS)
            shortcuts.add(this._makeShortcutRow(settings, handlerIds, key, title, subtitle));
        page.add(shortcuts);

        const overlay = new Adw.PreferencesGroup({ title: 'Overlay' });
        overlay.add(this._makeChoiceRow(settings, handlerIds, 'overlay-position', 'Position',
            [['bottom', 'Bottom'], ['top', 'Top']]));
        overlay.add(this._makeChoiceRow(settings, handlerIds, 'overlay-monitor', 'Screen',
            [['primary', 'Primary'], ['focused', 'With the Focused Window']]));
        page.add(overlay);

        window.add(page);
    }

    _openSettingsApp(window) {
        try {
            const app = Gio.AppInfo.get_all().find(a => a.get_id() === SETTINGS_APP_ID);
            if (!app) {
                window.add_toast(new Adw.Toast({ title: 'Transcriber Settings is not installed' }));
                return;
            }
            app.launch([], window.get_display().get_app_launch_context());
        } catch (e) {
            window.add_toast(new Adw.Toast({ title: `Could not open Transcriber Settings: ${e.message}` }));
        }
    }

    /** @param {Array<[string, string]>} choices - value and label */
    _makeChoiceRow(settings, handlerIds, key, title, choices) {
        const row = new Adw.ComboRow({ title, model: Gtk.StringList.new(choices.map(([, label]) => label)) });
        const refresh = () => {
            row.selected = choices.findIndex(([value]) => value === settings.get_string(key));
        };
        refresh();
        handlerIds.push(settings.connect(`changed::${key}`, refresh));
        row.connect('notify::selected', () => {
            const value = choices[row.selected]?.[0];
            if (value && value !== settings.get_string(key)) settings.set_string(key, value);
        });
        return row;
    }

    _makeShortcutRow(settings, handlerIds, key, title, subtitle) {
        const row = new Adw.ActionRow({ title, subtitle, activatable: true });

        const label = new ShortcutLabel({
            disabled_text: 'Disabled',
            valign: Gtk.Align.CENTER,
        });

        const reset = new Gtk.Button({
            icon_name: 'edit-undo-symbolic',
            tooltip_text: 'Reset to default',
            valign: Gtk.Align.CENTER,
            css_classes: ['flat'],
        });
        reset.connect('clicked', () => settings.reset(key));

        // GSettings stores accelerators as string[]; display the first entry
        const refresh = () => {
            label.set_accelerator(settings.get_strv(key)[0] ?? '');
            reset.set_sensitive(settings.get_user_value(key) !== null);
        };
        refresh();
        handlerIds.push(settings.connect(`changed::${key}`, refresh));

        row.add_suffix(label);
        row.add_suffix(reset);
        row.connect('activated', () => this._captureShortcut(row, settings, key, title));
        return row;
    }

    /**
     * Modal dialog that records the next key combination into `key`.
     * Esc cancels, Backspace clears (unbinds) the shortcut.
     *
     * Note: combinations GNOME Shell already grabs (including this
     * extension's current bindings) are consumed by the compositor and never
     * reach this dialog.
     */
    _captureShortcut(parent, settings, key, title) {
        const status = new Adw.StatusPage({
            icon_name: 'preferences-desktop-keyboard-shortcuts-symbolic',
            title: 'Press a key combination',
            description: 'Esc to cancel · Backspace to disable',
        });
        const toolbar = new Adw.ToolbarView({ content: status });
        toolbar.add_top_bar(new Adw.HeaderBar());

        const dialog = new Adw.Dialog({
            title,
            content_width: 420,
            child: toolbar,
        });

        const controller = new Gtk.EventControllerKey({
            propagation_phase: Gtk.PropagationPhase.CAPTURE,
        });
        controller.connect('key-pressed', (_c, keyval, _keycode, state) => {
            const mask  = state & Gtk.accelerator_get_default_mod_mask() & ~Gdk.ModifierType.LOCK_MASK;
            const lower = Gdk.keyval_to_lower(keyval);

            if (mask === 0 && lower === Gdk.KEY_Escape) {
                dialog.close();
                return Gdk.EVENT_STOP;
            }
            if (mask === 0 && lower === Gdk.KEY_BackSpace) {
                settings.set_strv(key, []);
                dialog.close();
                return Gdk.EVENT_STOP;
            }
            // Modifier-only presses aren't valid yet — wait for the full combo.
            if (!Gtk.accelerator_valid(lower, mask))
                return Gdk.EVENT_STOP;
            // Global shortcuts without a modifier would swallow ordinary typing.
            // The cancel shortcut is only grabbed while recording, so allow it.
            if (mask === 0 && key !== 'cancel-recording' && Gdk.keyval_to_unicode(lower) !== 0) {
                status.set_description('Add a modifier such as Ctrl, Alt or Super');
                return Gdk.EVENT_STOP;
            }

            const accel = Gtk.accelerator_name(lower, mask);
            const taken = SHORTCUTS.find(([other]) => other !== key && settings.get_strv(other).includes(accel));
            if (taken) {
                status.set_description(`Already used for “${taken[1]}”`);
                return Gdk.EVENT_STOP;
            }

            settings.set_strv(key, [accel]);
            dialog.close();
            return Gdk.EVENT_STOP;
        });
        dialog.add_controller(controller);
        dialog.present(parent);
    }
}
