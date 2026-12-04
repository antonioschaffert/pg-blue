// Renders the pg-blue app icon (1024x1024 PNG) from assets/logo.jpg:
// the logo, zoomed slightly to trim its black margin, clipped to the
// macOS rounded-square icon shape with a soft drop shadow.
// Usage: swift packaging/make-icon.swift assets/logo.jpg out.png
import AppKit

let args = CommandLine.arguments
let input = args.count > 1 ? args[1] : "assets/logo.jpg"
let out = args.count > 2 ? args[2] : "icon.png"
guard let logo = NSImage(contentsOfFile: input) else {
    fatalError("cannot read \(input)")
}

let size: CGFloat = 1024
let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size),
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
NSGraphicsContext.current!.imageInterpolation = .high
let ctx = NSGraphicsContext.current!.cgContext

// macOS icon grid: ~824px rounded square centred in 1024.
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
let zoom: CGFloat = 1.18
let w = rect.width * zoom
logo.draw(in: CGRect(x: rect.midX - w / 2, y: rect.midY - w / 2, width: w, height: w))
ctx.restoreGState()

NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
