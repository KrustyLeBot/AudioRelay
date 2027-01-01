#!/usr/bin/env python3
"""Derives the manifest of AudioRelay.aar from the app's own manifest.

Same permissions, service and screens, minus what only the standalone app needs:
the launcher icon and the self-update. The headset trigger is off until the host
app calls AudioRelay.setEnabled().

Usage: library-manifest.py <app manifest> <library manifest>
"""
import sys
import xml.etree.ElementTree as ET

NS = "http://schemas.android.com/apk/res/android"
A = "{%s}" % NS
ET.register_namespace("android", NS)

tree = ET.parse(sys.argv[1])
root = tree.getroot()


def child(parent, tag, name):
    return next(e for e in parent.findall(tag) if e.get(A + "name") == name)


root.remove(child(root, "uses-permission", "android.permission.REQUEST_INSTALL_PACKAGES"))

app = root.find("application")
app.attrib.clear()  # label, icon and theme belong to the host app
app.remove(child(app, "receiver", ".UpdateReceiver"))

main = child(app, "activity", ".MainActivity")
main.remove(main.find("intent-filter"))
main.set(A + "exported", "false")
main.set(A + "label", "AudioRelay")
main.set(A + "theme", "@android:style/Theme.DeviceDefault.NoActionBar")

child(app, "activity", ".UsbActivity").set(A + "enabled", "false")

tree.write(sys.argv[2], encoding="utf-8", xml_declaration=True)
