#ifdef VERTEX

layout(location = 0) in vec2 VertexCoord;
layout(location = 1) in vec2 TexCoord;
out vec2 vTex;

void main()
{
    vTex = TexCoord;
    gl_Position = vec4(VertexCoord, 0.0, 1.0);
}

#endif

#ifdef FRAGMENT

uniform sampler2D Texture;
uniform float FrameCount;
uniform float FrameDirection;
uniform vec2 TextureSize;
uniform vec2 InputSize;
uniform vec2 OutputSize;
uniform float uBrightness;
uniform float uSaturation;
uniform vec4 uColorTint;

in vec2 vTex;
out vec4 fragColor;

#define timeSeconds (FrameCount / 60.0)
#define brightness uBrightness
#define saturation uSaturation
#define tint uColorTint
#define sourceWidth TextureSize.x
#define sourceHeight TextureSize.y
#define outputWidth OutputSize.x
#define outputHeight OutputSize.y
#define sourceIsSrgb 1.0

vec3 ApplyDisplayScanlines(vec3 color, float pixelY, float strength)
{
    float scan = sin(pixelY * 3.14159265);
    scan = scan * scan;
    return color * (1.0 - scan * strength);
}

// The screen is shaped in real proportions (`shape` = the output's
// aspect, height = 1): the glass, its rounded corners and its soft
// border are measured from the screen position, so they are the same
// size on all four sides of a wide picture. The curve only bends where
// the picture is sampled.
const float CURVE = 0.06;      // bulge: magnifies the centre, none at the corners
const float BOW = 0.045;       // how far every glass edge bows in at the corners
const float CORNER = 0.12;     // corner radius (fraction of the height)
const float EDGE = 0.09;       // soft border width (fraction of the height)
const float INSET = 0.02;      // black margin around the glass

// Picture coordinates (0..1) for screen point q.
vec2 crt(vec2 q, vec2 shape)
{
    vec2 p = (q - 0.5) * 2.0;
    vec2 phys = p * shape;
    float r2 = dot(phys, phys) / dot(shape, shape);
    return p * (1.0 - CURVE * (1.0 - r2)) * 0.5 + 0.5;
}

// 1 inside the glass, fading to 0 over EDGE at every edge and corner.
// Every edge bows by the same BOW at its ends, so the top and bottom
// curve like the sides; the middle of each edge keeps the same margin.
float glass(vec2 q, vec2 shape)
{
    vec2 a = abs(q - 0.5) * 2.0 * shape;
    vec2 t = a.yx / shape.yx;
    a += BOW * t * t;
    vec2 b = shape - vec2(INSET + CORNER);
    float d = length(max(a - b, 0.0)) + min(max(a.x - b.x, a.y - b.y), 0.0) - CORNER;
    return 1.0 - smoothstep(-EDGE, 0.0, d);
}

void main()
{
    vec2 sourceSize = vec2(max(sourceWidth, 1.0), max(sourceHeight, 1.0));
    vec2 shape = vec2(max(outputWidth, 1.0) / max(outputHeight, 1.0), 1.0);
    vec2 q = vTex;
    vec2 uv = clamp(crt(q, shape), 0.0, 1.0);

    float chroma = 1.5 / sourceSize.x;
    vec3 color;
    color.r = texture(Texture, uv + vec2(chroma, 0.0)).r;
    color.g = texture(Texture, uv).g;
    color.b = texture(Texture, uv - vec2(chroma, 0.0)).b;

    color = ApplyDisplayScanlines(color, gl_FragCoord.y, 0.22);

    // Vignette by real distance from the centre, even on every side.
    vec2 phys = (q - 0.5) * 2.0 * shape;
    float vignette = 1.0 - 0.32 * dot(phys, phys) / dot(shape, shape);
    color *= clamp(vignette, 0.0, 1.0);
    color *= glass(q, shape);

    color *= brightness;

    float luma = dot(color, vec3(0.299, 0.587, 0.114));
    color = mix(vec3(luma, luma, luma), color, saturation);
    color *= tint.rgb;

    fragColor = vec4(color, tint.a);
}

#endif
