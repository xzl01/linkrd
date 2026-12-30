// SPDX-License-Identifier: MIT
// Local GNOME Shell bridge used by Linkrd's GNOME window listing and focus.
import Gio from 'gi://Gio';
import Meta from 'gi://Meta';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const BUS_NAME = 'org.linkrd.GnomeBridge';
const OBJECT_PATH = '/org/linkrd/GnomeBridge';
const IFACE_XML = `
<node>
  <interface name='org.linkrd.GnomeBridge'>
    <method name='Ping'>
      <arg type='s' direction='out' name='reply'/>
    </method>
    <method name='FocusWindow'>
      <arg type='u' direction='in' name='pid'/>
      <arg type='s' direction='in' name='title'/>
      <arg type='s' direction='out' name='json'/>
    </method>
    <method name='ListWindows'>
      <arg type='s' direction='out' name='json'/>
    </method>
    <method name='FocusWindowById'>
      <arg type='s' direction='in' name='windowId'/>
      <arg type='s' direction='out' name='json'/>
    </method>
  </interface>
</node>`;

function normalWindows() {
  return global.display.get_tab_list(Meta.TabList.NORMAL_ALL, null);
}

function windowPayload(win) {
  return {
    windowId: 'gnome:' + win.get_id(),
    appId: win.get_wm_class() || '',
    title: win.get_title() || '',
    pid: win.get_pid ? win.get_pid() : null,
    focused: win.has_focus(),
    minimized: win.minimized,
  };
}

function activate(win) {
  if (win.minimized) win.unminimize();
  Main.activateWindow(win, global.get_current_time());
  return JSON.stringify({
    ok: true,
    windowId: 'gnome:' + win.get_id(),
    nativeWindowId: String(win.get_id()),
  });
}

export default class LinkrdGnomeBridgeExtension extends Extension {
  enable() {
    this._nameId = 0;
    this._exported = Gio.DBusExportedObject.wrapJSObject(IFACE_XML, {
      Ping: () => 'pong',
      ListWindows: () => JSON.stringify({windows: normalWindows().map(windowPayload)}),
      FocusWindow: (pid, title) => {
        const matches = normalWindows().filter(w => w.get_pid && w.get_pid() === pid);
        let win = title ? matches.find(w => (w.get_title() || '') === title) : null;
        if (!win && matches.length === 1) win = matches[0];
        if (!win) return JSON.stringify({ok: false, error: 'not_found'});
        return activate(win);
      },
      FocusWindowById: (windowId) => {
        const wanted = String(windowId || '');
        const key = wanted.startsWith('gnome:') ? wanted : 'gnome:' + wanted;
        const win = normalWindows().find(w => 'gnome:' + w.get_id() === key);
        if (!win) return JSON.stringify({ok: false, error: 'not_found'});
        return activate(win);
      },
    });
    this._exported.export(Gio.DBus.session, OBJECT_PATH);
    this._nameId = Gio.bus_own_name_on_connection(
      Gio.DBus.session, BUS_NAME, Gio.BusNameOwnerFlags.NONE, null, null);
  }

  disable() {
    if (this._nameId) {
      Gio.bus_unown_name(this._nameId);
      this._nameId = 0;
    }
    if (this._exported) {
      this._exported.unexport();
      this._exported = null;
    }
  }
}
