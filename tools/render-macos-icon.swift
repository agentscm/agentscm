#!/usr/bin/env swift
// Renders engine/tools/assets/agentscm-app-icon.svg into either:
//   - default: 1024x1024 transparent RGBA app icon PNG (white mark on dark matte indigo squircle)
//   - --menubar: 36x36 (@2x) transparent monochrome template PNG for macOS NSStatusItem
import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let args = CommandLine.arguments
let menubarMode = args.count == 4 && args[1] == "--menubar"
guard (args.count == 3) || menubarMode else {
    fputs("usage: render-macos-icon.swift [--menubar] <input.svg> <output.png>\n", stderr)
    exit(2)
}

let svgPath = menubarMode ? args[2] : args[1]
let outPath = menubarMode ? args[3] : args[2]
let svg = try String(contentsOfFile: svgPath, encoding: .utf8)

let tRegex = try NSRegularExpression(
    pattern: #"translate\(([-\d.]+)\s+([-\d.]+)\)\s+scale\(([-\d.]+)\)"#)
let dRegex = try NSRegularExpression(pattern: #"\bd="([^"]+)""#)
let ns = svg as NSString
let full = NSRange(location: 0, length: ns.length)
guard let tm = tRegex.firstMatch(in: svg, range: full),
      let dm = dRegex.firstMatch(in: svg, range: full),
      let tx = Double(ns.substring(with: tm.range(at: 1))),
      let ty = Double(ns.substring(with: tm.range(at: 2))),
      let sc = Double(ns.substring(with: tm.range(at: 3)))
else {
    fputs("error: failed to parse vector transform/path from \(svgPath)\n", stderr)
    exit(1)
}
let dStr = ns.substring(with: dm.range(at: 1))

let size = menubarMode ? 36 : 1024
let cs = CGColorSpaceCreateDeviceRGB()
guard let ctx = CGContext(
    data: nil,
    width: size,
    height: size,
    bitsPerComponent: 8,
    bytesPerRow: size * 4,
    space: cs,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
) else {
    fputs("error: failed to create CGContext\n", stderr)
    exit(1)
}

ctx.translateBy(x: 0, y: CGFloat(size))
ctx.scaleBy(x: 1, y: -1)
ctx.setAllowsAntialiasing(true)
ctx.setShouldAntialias(true)
ctx.clear(CGRect(x: 0, y: 0, width: size, height: size))

if !menubarMode {
    let bgRect = CGRect(x: 100, y: 100, width: 824, height: 824)
    let bgPath = CGPath(roundedRect: bgRect, cornerWidth: 185, cornerHeight: 185, transform: nil)

    ctx.saveGState()
    ctx.addPath(bgPath)
    ctx.clip()
    let colors = [
        CGColor(srgbRed: 0x24 / 255.0, green: 0x1d / 255.0, blue: 0x51 / 255.0, alpha: 1.0),
        CGColor(srgbRed: 0x1d / 255.0, green: 0x16 / 255.0, blue: 0x45 / 255.0, alpha: 1.0),
    ] as CFArray
    if let grad = CGGradient(colorsSpace: cs, colors: colors, locations: [0.0, 1.0]) {
        ctx.drawLinearGradient(
            grad, start: CGPoint(x: 512, y: 100), end: CGPoint(x: 512, y: 924), options: [])
    }
    ctx.restoreGState()

    let rimRect = CGRect(x: 101.5, y: 101.5, width: 821, height: 821)
    let rimPath = CGPath(roundedRect: rimRect, cornerWidth: 183.5, cornerHeight: 183.5, transform: nil)
    ctx.saveGState()
    ctx.addPath(rimPath)
    ctx.setStrokeColor(CGColor(srgbRed: 1.0, green: 1.0, blue: 1.0, alpha: 0.10))
    ctx.setLineWidth(3.0)
    ctx.strokePath()
    ctx.restoreGState()
}

// Parse M/L/Z subpaths from SVG d attribute
let path = CGMutablePath()
let spRegex = try NSRegularExpression(pattern: #"M[^Z]+Z"#)
let numRegex = try NSRegularExpression(pattern: #"-?\d+(?:\.\d+)?"#)
let dNS = dStr as NSString

// In menubar mode, fill 30/36 px tall (clean padding inside 36x36 @2x) centered at (18, 18).
let effScale: Double
let effTx: Double
let effTy: Double
if menubarMode {
    let factor = 32.0 / 540.0
    effScale = sc * factor
    effTx = 18.0 + (tx - 512.0) * factor
    effTy = 18.0 + (ty - 512.0) * factor
} else {
    effScale = sc
    effTx = tx
    effTy = ty
}

for m in spRegex.matches(in: dStr, range: NSRange(location: 0, length: dNS.length)) {
    let sp = dNS.substring(with: m.range)
    let spNS = sp as NSString
    let nums = numRegex.matches(in: sp, range: NSRange(location: 0, length: spNS.length))
        .compactMap { Double(spNS.substring(with: $0.range)) }
    var i = 0
    while i + 1 < nums.count {
        let pt = CGPoint(x: nums[i] * effScale + effTx, y: nums[i + 1] * effScale + effTy)
        if i == 0 { path.move(to: pt) } else { path.addLine(to: pt) }
        i += 2
    }
    path.closeSubpath()
}

ctx.saveGState()
ctx.addPath(path)
if menubarMode {
    ctx.setFillColor(CGColor(srgbRed: 0.0, green: 0.0, blue: 0.0, alpha: 1.0))
} else {
    ctx.setFillColor(CGColor(srgbRed: 1.0, green: 0xfd / 255.0, blue: 0xf8 / 255.0, alpha: 1.0))
}
ctx.fillPath(using: .evenOdd)
ctx.restoreGState()

guard let img = ctx.makeImage(),
      let dest = CGImageDestinationCreateWithURL(
          URL(fileURLWithPath: outPath) as CFURL, UTType.png.identifier as CFString, 1, nil)
else {
    fputs("error: failed to write \(outPath)\n", stderr)
    exit(1)
}
CGImageDestinationAddImage(dest, img, nil)
guard CGImageDestinationFinalize(dest) else {
    fputs("error: failed to finalize \(outPath)\n", stderr)
    exit(1)
}
