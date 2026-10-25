/* Jarvis orb — a state-reactive visual.
 *
 * The orb is not decoration: its animation is driven by the real turn state
 * (idle / listening / thinking / speaking / error). If the state is unknown the
 * orb sits still rather than faking activity, because a spinner that never
 * resolves teaches the operator to ignore it.
 */
(function () {
  'use strict';

  var canvas = document.getElementById('orb');
  if (!canvas) return;
  var ctx = canvas.getContext('2d');

  var DPR = Math.min(window.devicePixelRatio || 1, 2);
  var SIZE = 168;
  canvas.width = SIZE * DPR;
  canvas.height = SIZE * DPR;
  canvas.style.width = SIZE + 'px';
  canvas.style.height = SIZE + 'px';
  ctx.scale(DPR, DPR);

  var PALETTES = [
    { core: '#4cc2ff', edge: '#7c5cff' },
    { core: '#3fb950', edge: '#4cc2ff' },
    { core: '#d29922', edge: '#f85149' }
  ];
  var palette = 0;

  var state = 'idle';
  var t = 0;

  /* Per-state motion. `amp` is how far the shell deforms; `speed` how fast it
   * breathes. Idle is deliberately almost still. */
  var MOTION = {
    idle:      { amp: 0.045, speed: 0.008, glow: 0.35 },
    listening: { amp: 0.10,  speed: 0.030, glow: 0.75 },
    thinking:  { amp: 0.075, speed: 0.055, glow: 0.60 },
    speaking:  { amp: 0.13,  speed: 0.040, glow: 0.90 },
    error:     { amp: 0.06,  speed: 0.020, glow: 0.55 }
  };

  function setState(next) {
    if (MOTION[next]) state = next;
  }

  function cyclePalette() {
    palette = (palette + 1) % PALETTES.length;
  }

  function draw() {
    var m = MOTION[state] || MOTION.idle;
    var pal = PALETTES[palette];
    var cx = SIZE / 2;
    var cy = SIZE / 2;
    var base = SIZE * 0.30;

    ctx.clearRect(0, 0, SIZE, SIZE);
    t += m.speed;

    /* outer glow */
    var g = ctx.createRadialGradient(cx, cy, base * 0.2, cx, cy, base * 2.4);
    g.addColorStop(0, hexA(pal.core, 0.22 * m.glow));
    g.addColorStop(0.55, hexA(pal.edge, 0.10 * m.glow));
    g.addColorStop(1, 'rgba(0,0,0,0)');
    ctx.fillStyle = g;
    ctx.fillRect(0, 0, SIZE, SIZE);

    /* three deforming shells, offset in phase so they never look like one blob */
    for (var ring = 0; ring < 3; ring++) {
      var phase = t + ring * 1.7;
      var radius = base * (1 + ring * 0.16);
      var amp = m.amp * (1 - ring * 0.22);
      ctx.beginPath();
      for (var i = 0; i <= 120; i++) {
        var a = (i / 120) * Math.PI * 2;
        var wob = Math.sin(a * 3 + phase * 2) * amp +
                  Math.sin(a * 5 - phase * 1.3) * amp * 0.6;
        var r = radius * (1 + wob);
        var x = cx + Math.cos(a) * r;
        var y = cy + Math.sin(a) * r;
        if (i === 0) ctx.moveTo(x, y); else ctx.lineTo(x, y);
      }
      ctx.closePath();
      ctx.strokeStyle = hexA(ring === 0 ? pal.core : pal.edge, 0.55 - ring * 0.14);
      ctx.lineWidth = 1.4 - ring * 0.3;
      ctx.stroke();
    }

    /* bright core */
    var c = ctx.createRadialGradient(cx, cy, 0, cx, cy, base * 0.62);
    c.addColorStop(0, hexA(pal.core, 0.85));
    c.addColorStop(0.6, hexA(pal.edge, 0.30));
    c.addColorStop(1, 'rgba(0,0,0,0)');
    ctx.fillStyle = c;
    ctx.beginPath();
    ctx.arc(cx, cy, base * 0.62, 0, Math.PI * 2);
    ctx.fill();

    requestAnimationFrame(draw);
  }

  /* '#rrggbb' + alpha -> rgba(). Kept local so the palette stays readable. */
  function hexA(hex, a) {
    var n = parseInt(hex.slice(1), 16);
    var r = (n >> 16) & 255, g = (n >> 8) & 255, b = n & 255;
    return 'rgba(' + r + ',' + g + ',' + b + ',' + a + ')';
  }

  canvas.addEventListener('click', cyclePalette);

  window.JarvisOrb = { setState: setState, cyclePalette: cyclePalette };
  requestAnimationFrame(draw);
})();
