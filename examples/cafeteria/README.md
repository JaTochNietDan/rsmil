# Cafeteria rotation

Run `mise run serve-cafeteria` from the repository root. In RSMIL Player, choose **Network URL**, enter `http://127.0.0.1:8787/cafeteria.smil`, and click **Play**. The server logs requests and supports HTTP byte ranges for media seeking. Ctrl-C in the server terminal stops it.

A three-minute sequence begins at a fixed UTC wall-clock instant and repeats indefinitely. At minutes 00, 03, 06 and so on, an eight-second espresso spot alternates with a seven-second pizza spot four times. The next minute displays the lunch board. The third minute repeats a 7.5-second moving snow menu eight times. A late join goes straight to the current spot and position. All media references are relative so the directory can also be served from a different host. [SMIL timing and synchronization](https://www.w3.org/TR/SMIL3/smil-timing.html)

The player checks for a revised playlist every 60 seconds. This interval starts when you open the playlist and is independent of the wall-clock menu flips. Edit the served SMIL file while the player runs to try a schedule update. An unchanged response leaves playback in place.

## Media credits

The three WebM files combine downloaded footage with original signage artwork and fictional menu prices. Each source page identifies the Mixkit Stock Video Free License. [Mixkit licenses](https://mixkit.co/license/)

| Example asset | Source footage |
| --- | --- |
| `assets/coffee.webm` | [Cup being filled with coffee in a coffee machine](https://mixkit.co/free-stock-video/cup-being-filled-with-coffee-in-a-coffee-machine-41865/) |
| `assets/pizza.webm` | [Chef shaping a pizza](https://mixkit.co/free-stock-video/chef-shaping-a-pizza-42469/) |
| `assets/snow-menu.webm` | [Snow falling in a pine forest](https://mixkit.co/free-stock-video/snow-falling-in-a-pine-forest-3352/) |

The still at `assets/winter-lunch.png` was generated with the built-in image generator using this prompt.

> Landscape 16:9 edge-to-edge cafeteria digital signage, a refined winter lunch menu. Dark spruce green field, generous cream lettering large enough for viewing across the room, restrained copper accents. On the right a beautiful editorial food photograph of a bowl of tomato soup and a golden grilled cheese sandwich. On the left set exactly these lines in legible type: 'Cafeteria' / 'Winter lunch' / 'Tomato soup   $4' / 'Grilled cheese   $6' / 'Soup + sandwich   $9'. No other text, logos, frames or mockup. Use proportionate margins and strong alignment.
