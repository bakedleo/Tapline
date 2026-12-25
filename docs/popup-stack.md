<!-- The same text as docs/popup-stack.md of Porchlight (f423bef), MIT License, Copyright (c) 2026 Porchlight contributors.
     Both apps follow it: change it only in both. In Tapline: rust/screen/src/stack.rs and stacked.rs. -->

# Shared popup stack, version 1

Lets separate apps put their popup windows in one stack, so they never cover each other.
There is no leader: each app works out the whole stack with the same rules and moves only
its own windows. An app on its own behaves as if this did not exist.

## Finding each other

Every stacked window carries these window properties (`SetProp`), as 64-bit values:

| Property | Value |
| --- | --- |
| `PopupStack.Version` | 1 |
| `PopupStack.Order` | position in the stack, lowest nearest the corner; never 0 |
| `PopupStack.Corner` | 1 top left, 2 top right, 3 bottom left, 4 bottom right |
| `PopupStack.Monitor` | position of the monitor in use, see below |
| `PopupStack.Size` | normal size in physical pixels: width in the high 32 bits, height in the low 32 |

- No value is ever 0: `GetProp` could not tell it from a missing property.
- Monitor: `left` and `top` of `rcMonitor` (`GetMonitorInfo`) as signed 32-bit numbers, the top
  bit of each flipped (XOR `0x80000000`), left in the high 32 bits and top in the low 32.
  A monitor at 0,0 is `0x8000000080000000`; one at -2560,0 is `0x7FFFF60080000000`.
- Each app lists the visible top-level windows with `EnumWindows` and reads the properties. It
  ignores a window if a value is missing or 0, the corner is not 1 to 4, the monitor matches no
  current one, or the width or height is 0. A size that is too big is clamped by `stack_rects`,
  not ignored.
- Later versions may only add properties; a higher version is read as version 1.
- The registered message `PopupStack.Changed` tells other windows to look again; it carries no
  data. It is posted to every window that has `PopupStack.Version`, whichever stack it is in.

## Layout

- A stack is all windows with the same monitor and corner, sorted by order, then by window
  handle (as unsigned 64-bit numbers).
- Both apps use `stack_rects` (`src/core/placement.rs`) on the monitor's work area.
  Gap = 12 x dpi / 96, rounded down. An app may use a gap of its own only while no other app is
  in the stack.
- An app moves only its own windows, never one being dragged or in full screen. It lays out
  again when the drag or the full screen ends, even if nothing published changed.

## Joining and leaving

1. A new window's order is the larger of `GetTickCount64` x 2^20 and the highest order in the
   stack + 2^20 (its own old order left out).
2. Place and show the window, set the properties with the version last, then post the message
   and lay out again.
3. A window leaves when closed, hidden or dragged out. Remove the version first, then the rest,
   and post the message before destroying the window.
4. A window in full screen stays in the stack with its normal size. A window being dragged keeps
   its properties and place until it is dropped.

## Changing

- Several values at once: remove the version, set the values, set the version again.
- Post the message only when a published value has changed, never after merely moving windows.
- Before publishing a size, limit the window to the work area less the gaps, keeping the
  picture's shape.
- A dropped window joins where `drop_slot` (`src/core/placement.rs`) says, with a reach of
  48 x dpi / 96 pixels, counting the windows of all apps. Its order is halfway between its
  neighbours, or 2^20 below the first. Dropped last, or into an empty stack: the joining rule.
  If no number is free there, it takes the next place that has one.
- "Back to stack" puts a window at the end.
- A window that changes corner or monitor keeps its order.
- When displays change, each app publishes the monitor now in use.
- While an app has a stacked window, it does the whole layout again every 2 seconds, with the
  work area and dpi read anew, and moves windows only if the result differs.

## Requirements

Both apps are 64-bit, per-monitor DPI aware (V2) and not elevated. Stacked windows have no
invisible frame.

## Shared test cases for stack_rects

Work areas and results are x, y, width, height.

1. Area 0,0,1920,1032; bottom right; gap 12; sizes 480x270, 640x360.
   Results: 1428,750,480,270; 1268,378,640,360
2. Area 0,0,1920,1032; top left; gap 12; sizes 640x360, 480x270, 480x270.
   Results: 12,12,640,360; 12,384,480,270; 12,666,480,270
3. Area 0,0,1920,1032; bottom right; gap 12; sizes 640x360, 480x270, 480x270, 480x270.
   Results: 1268,660,640,360; 1428,378,480,270; 1428,96,480,270; 776,750,480,270
4. Area 0,0,1920,1032; top right; gap 12; sizes 293x640, 480x270, 480x270.
   Results: 1615,12,293,640; 1428,664,480,270; 936,12,480,270
5. Area -2560,0,2560,1392; bottom left; gap 18; sizes 720x405, 960x540, 720x405.
   Results: -2542,969,720,405; -2542,411,960,540; -1564,969,720,405
6. Area 0,0,1000,600; bottom right; gap 12; sizes 480x270 five times.
   Results: 508,318,480,270; 508,36,480,270; 16,318,480,270; 16,36,480,270; 508,318,480,270
