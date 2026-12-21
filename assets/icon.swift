// Draws the app icon. Regenerate with assets/make-icon.sh.
import AppKit

let size = 1024.0
let out = CommandLine.arguments[1]
let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size), bitsPerSample: 8,
    samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
    bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
let g = NSGraphicsContext.current!.cgContext

func rgb(_ hex: UInt32, _ a: Double = 1) -> CGColor {
    CGColor(
        red: Double((hex >> 16) & 0xff) / 255, green: Double((hex >> 8) & 0xff) / 255,
        blue: Double(hex & 0xff) / 255, alpha: a)
}

// macOS icon grid: 824 pt plate centred on a 1024 canvas
let plate = CGRect(x: 100, y: 100, width: 824, height: 824)
let shape = CGPath(roundedRect: plate, cornerWidth: 186, cornerHeight: 186, transform: nil)

g.saveGState()
g.setShadow(offset: CGSize(width: 0, height: -12), blur: 28, color: rgb(0x000000, 0.45))
g.addPath(shape)
g.setFillColor(rgb(0x1a1917))
g.fillPath()
g.restoreGState()

g.saveGState()
g.addPath(shape)
g.clip()
let grad = CGGradient(
    colorsSpace: CGColorSpaceCreateDeviceRGB(),
    colors: [rgb(0x34302a), rgb(0x141312)] as CFArray, locations: [0, 1])!
g.drawLinearGradient(
    grad, start: CGPoint(x: 0, y: plate.maxY), end: CGPoint(x: 0, y: plate.minY), options: [])

// graph grid: the 0 dB line and two gain lines
let mid = plate.midY
for (dy, a) in [(0.0, 0.34), (170.0, 0.12), (-170.0, 0.12)] {
    g.setStrokeColor(rgb(0xece6da, a))
    g.setLineWidth(6)
    g.move(to: CGPoint(x: plate.minX, y: mid + dy))
    g.addLine(to: CGPoint(x: plate.maxX, y: mid + dy))
    g.strokePath()
}

// response curve: low cut, bell boost, dip, high shelf
let pts: [(Double, Double)] = [
    (-40, -330), (110, -150), (250, 60), (390, 180), (520, 20), (610, -90), (720, 20), (870, 40),
].map { (plate.minX + $0.0, mid + $0.1) }
let curve = CGMutablePath()
curve.move(to: CGPoint(x: pts[0].0, y: pts[0].1))
for i in 0..<(pts.count - 1) {
    // Catmull-Rom segment as a cubic Bezier
    let p0 = pts[max(i - 1, 0)], p1 = pts[i], p2 = pts[i + 1], p3 = pts[min(i + 2, pts.count - 1)]
    curve.addCurve(
        to: CGPoint(x: p2.0, y: p2.1),
        control1: CGPoint(x: p1.0 + (p2.0 - p0.0) / 6, y: p1.1 + (p2.1 - p0.1) / 6),
        control2: CGPoint(x: p2.0 - (p3.0 - p1.0) / 6, y: p2.1 - (p3.1 - p1.1) / 6))
}
let area = curve.mutableCopy()!
area.addLine(to: CGPoint(x: pts.last!.0, y: mid))
area.addLine(to: CGPoint(x: pts[0].0, y: mid))
area.closeSubpath()
// tint boosts only, so the 0 dB line reads as the reference
g.saveGState()
g.clip(to: CGRect(x: plate.minX, y: mid, width: plate.width, height: plate.height))
g.addPath(area)
g.setFillColor(rgb(0xf0a43a, 0.3))
g.fillPath()
g.restoreGState()

g.addPath(curve)
g.setStrokeColor(rgb(0xece6da))
g.setLineWidth(34)
g.setLineCap(.round)
g.setLineJoin(.round)
g.strokePath()

// band handles
for (i, hex) in [(3, 0xf0a43a as UInt32), (5, 0x6fb0ea)] {
    let c = CGRect(x: pts[i].0 - 50, y: pts[i].1 - 50, width: 100, height: 100)
    g.setFillColor(rgb(hex))
    g.fillEllipse(in: c)
    g.setStrokeColor(rgb(0x141312))
    g.setLineWidth(14)
    g.strokeEllipse(in: c)
}
g.restoreGState()

// top edge highlight
g.addPath(CGPath(roundedRect: plate.insetBy(dx: 3, dy: 3), cornerWidth: 183, cornerHeight: 183, transform: nil))
g.setStrokeColor(rgb(0xffffff, 0.07))
g.setLineWidth(6)
g.strokePath()

try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
