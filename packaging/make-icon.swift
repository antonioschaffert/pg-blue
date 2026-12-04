// Renders the pg-blue app icon to a 1024x1024 PNG.
// Usage: swift packaging/make-icon.swift out.png
import AppKit

let size: CGFloat = 1024
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "icon.png"

let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size),
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
let ctx = NSGraphicsContext.current!.cgContext

// macOS icon grid: ~824pt rounded square centred in 1024.
let inset: CGFloat = 100
let rect = CGRect(x: inset, y: inset, width: size - 2 * inset, height: size - 2 * inset)
let path = CGPath(roundedRect: rect, cornerWidth: 185, cornerHeight: 185, transform: nil)

ctx.saveGState()
ctx.setShadow(offset: CGSize(width: 0, height: -12), blur: 28,
              color: NSColor.black.withAlphaComponent(0.35).cgColor)
ctx.addPath(path)
ctx.setFillColor(NSColor.black.cgColor)
ctx.fillPath()
ctx.restoreGState()

ctx.saveGState()
ctx.addPath(path)
ctx.clip()
let colors = [
    NSColor(srgbRed: 0.20, green: 0.55, blue: 1.00, alpha: 1).cgColor,
    NSColor(srgbRed: 0.05, green: 0.22, blue: 0.62, alpha: 1).cgColor,
] as CFArray
let gradient = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB), colors: colors, locations: [0, 1])!
ctx.drawLinearGradient(gradient, start: CGPoint(x: 0, y: size - inset), end: CGPoint(x: 0, y: inset), options: [])

// Three stacked "table rows" behind the wordmark.
ctx.setFillColor(NSColor.white.withAlphaComponent(0.10).cgColor)
for i in 0..<3 {
    let y = inset + 120 + CGFloat(i) * 70
    ctx.fill(CGRect(x: inset + 90, y: y, width: rect.width - 180, height: 40))
}
ctx.restoreGState()

let font = NSFont.systemFont(ofSize: 400, weight: .heavy)
let text = NSAttributedString(string: "pg", attributes: [
    .font: font,
    .foregroundColor: NSColor.white,
])
let ts = text.size()
text.draw(at: CGPoint(x: (size - ts.width) / 2, y: (size - ts.height) / 2 + 70))

NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
