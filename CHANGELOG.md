# DeadChaps reader

## 1.0.34

- The Lobby tab loads again in matches where it stayed on the hideout. The game can keep leftover player records in memory from outside the match, and the reader took them for the people around you, so it stopped looking for your match.
- Much less processor use while a match loads, in the hideout and above all while spectating. The reader now asks the game's own list of players first, and only searches the game's memory when that list cannot answer.
- Your lobby can show sooner as a match loads.
- While spectating, letting the camera fly free no longer drops the match you are watching.

## 1.0.33

- The reader reads your own health, so auto clips can tell a close kill from an easy one. It also counts how many players on each team are alive, as the game's own top bar shows. No other player's health leaves the reader.

## 1.0.32

- The reader finds your match's mode every time it is there to find. Leftovers from earlier matches could use up the search first, and then the mode stayed unknown for the whole match.

## 1.0.31

- The reader no longer thinks Deadlock has closed when Windows is too short of memory to list running programs. It keeps reading the game instead of letting go of it and starting over.

## 1.0.30

- Your ping shows again in the Frame rate & ping widget and overlay piece. The reader was finding hundreds of records that look like the connection's and trusting none of them; it now tells them apart and follows the one that is live.
- The overlay timers come sooner when a match starts straight after one that fell through: the reader no longer carries the slower way of looking from the last attempt into the new match.

## 1.0.29

- Fixed the overlay timers after the Christmas update. The match clock, Mid Boss, rejuvenator and Unstable Rift timers had stopped showing because the update moved where the game keeps them, and so had anything else that follows the match clock.
- The heroes banned in your draft and the winner at the end of a match are read again too.

## 1.0.28

- A match you watched as a spectator is no longer listed as played. Since a recent game update the hideout seats you like a match does, and that reading could stand in for you when a watched match ended.

## 1.0.27

- Reads the hits you deal and take, your frame rate and ping, the objectives as they stand and fall, and a match you spectate, for the app's new Lobby widgets and overlay pieces. Each is read only while the app shows something that uses it.
- Reads your denies, last hits, healing, objective damage and the statue buffs you have picked up, for your own widgets in the Lobby.

## 1.0.26

- During a match the reader checks your kills, deaths, assists and ultimate every second instead of every five, and only tells the app when one of them changes, so auto clips catch the moment sooner.
- Sends the app your ultimate and hero damage for auto clips on their own. They stay out of the player list, so the app and DeadChaps never show your live damage.

## 1.0.25

- Your matches reach DeadChaps quicker on PCs short of memory. After a match the reader now waits a few seconds for Valve's details to arrive before it looks, and keeps looking a couple more times, where a slow PC used to get one early look and then give up.

## 1.0.24

- Reads which build you are playing on your hero, so DeadChaps can count your wins and losses on each build you play. Before this, a match only counted towards a build once its replay was analysed, which happens for about two matches in three.

## 1.0.23

- Your matches reach DeadChaps sooner after they end, by up to about a minute. Once the reader has a finished match's details it waits for Valve to publish the match, and it now checks for that every few seconds where it used to check about every half minute.
- Lighter on your PC after a match. While it waits for Valve the reader no longer reads through the game again every half minute.

## 1.0.22

- Works with the game updates of 30 November. They moved where the game keeps the Mid Boss and rejuvenator counts, the match clock and the match's number, so the timers read wrong and a match could go unlisted. All of them are read from their new places.

## 1.0.21

- Your match still reaches DeadChaps when you close the game straight after it. Valve takes about a minute to publish a finished match, and the reader could only check while the game was open, so closing it sooner lost the match's details. It now keeps checking for a few minutes after the game has closed.

## 1.0.20

- A match you have just played shows in the Companion the moment it ends, with your hero, your score and whether you won. Before, many matches only appeared once DeadChaps had the match's details, a quarter of an hour later or not at all if you closed the game straight after the match.
- The reader now reads each match's number from the game's own match rules. It used to rely on a line in the game's console that is often gone before it can be read, and a match with no number could not be listed or reported to DeadChaps when it ended.

## 1.0.19

- Easier on lower-end PCs while the game loads. On a slower PC the reader now rests in proportion to how long its reading takes, so it never uses more than three quarters of one processor core, and less on the Slow setting. On most PCs nothing changes.
- No longer reads the whole game a second time just after it has already found you. That extra read could take a slower PC 40 seconds of work for nothing.

## 1.0.18

- Works with the game update of 26 November. The update moved where the game keeps the match's rules, so the reader could not find them. The match timer, the Mid Boss and rejuvenator timers, bans and the end of the match are back, and pugs finish on their own again.

## 1.0.17

- The Lobby shows your party again after you join a friend's party from your own hideout. When someone was watching, their player stayed in the game's memory through the move, and the reader took that for your old hideout still being there, so it kept showing you alone until the match started. It now looks for the new hideout's players straight away.

## 1.0.16

- On Linux, your matches' details reach DeadChaps straight after each match again, as they do on Windows. The reader had stopped finding Valve's reply in the game under Proton. Thanks to the community member who found and fixed it.
- When the game has not yet written a match into your history, the reader can now tell which match Valve's reply belongs to from the game's own summary of that match, without asking Valve.

## 1.0.15

- The Lobby can show a new match's players a few seconds sooner. When a match starts loading, the reader now looks for its players straight away instead of a few seconds later, and still looks again at the old moment if they are not there yet, so a lobby is never shown later than before.

## 1.0.14

- Pugs played in a lobby you made yourselves now finish on their own. The reader finds the match and tells the Companion it is a DeadChaps private lobby, so the bot gets the match id without anyone typing it in. Before, the Companion never managed to report one.
- A private lobby on the Hidden King's side is now read as a match from the start, not as the hideout.

## 1.0.13

- Reads the whole game less often while nothing is happening, such as a game left open in the menus, and looks for the match timers a little later in the draft, when they are there to find. Fewer full reads in all, so less of your processor.

## 1.0.12

- Searches the game's memory several times faster, so each full read of the game uses much less of your processor, which matters most on lower-end PCs. It finds exactly what it found before.

## 1.0.11

- Works with the 20 October game update: every player's hero damage, ultimate timer and rejuvenator are read correctly again.

## 1.0.10

- Tells the Companion which team holds the rejuvenator, so it can clip your team taking the mid boss.

## 1.0.9

- After a match is cancelled, its players are no longer listed as your party in the hideout.

## 1.0.8

- The Light reading speed is now called Slow.

## 1.0.7

- Matches reach DeadChaps sooner: the reader looks for a match's replay details as soon as the game ends it, instead of up to two minutes later.
- A reading speed you can choose in the Companion's Settings: Fast for high-end PCs, Balanced, or Light for low-end PCs.

## 1.0.6

- No match timers in Street Brawl, which has no bridge buffs and no mid boss.

## 1.0.5

- A match read before the game's own match line turns up is no longer taken for the hideout. In Street Brawl this left the reads slow and Discord saying you were in the hideout.

## 1.0.4

- Much faster on PCs short of memory: while a match is on, the reader reads only the part of the game that is in RAM, so the Lobby fills and the timers show far sooner and the game is not slowed by the reader pulling memory back from the disk.

## 1.0.3

- The match timers show even when the reader cannot find the game's own line naming the match, which left some players with no timers at all.

## 1.0.2

- The match timers come back if the reader misses them at the start of a match: it now looks again every five minutes instead of giving up after its first few tries. This happened after watching a replay.

## 1.0.1

- Reads the game far more gently on PCs short of memory. It no longer reads the whole game over and over during a match while looking for the last match's replay details, it waits longer after a slow read, and its reads run at low priority so the game always comes first.

## 1.0.0

- The game reader as its own program, apart from the Companion app. It opens Deadlock with read access only, never writes to it or puts anything into it, and never uses the network.
