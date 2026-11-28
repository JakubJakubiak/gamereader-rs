use super::{encode_bmp, OcrLine, OcrOptions};
use anyhow::{anyhow, Result};
use image::RgbaImage;
use objc2::rc::Retained;
use objc2::AnyThread;
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
use objc2_vision::{
    VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};

pub struct Engine {
    langs: Retained<NSArray<NSString>>,
    lang_list: Vec<String>,
    fast: bool,
    correction: bool,
}

impl Engine {
    pub fn new(o: &OcrOptions) -> Result<Self> {
        let supported = supported_languages();
        let mut chosen: Vec<String> = Vec::new();
        for l in &o.langs {
            let prefix = l.split('-').next().unwrap_or(l).to_lowercase();
            if let Some(s) = supported
                .iter()
                .find(|s| s.eq_ignore_ascii_case(l) || s.to_lowercase().starts_with(&prefix))
            {
                if !chosen.contains(s) {
                    chosen.push(s.clone());
                }
            } else {
                eprintln!("[ocr] uwaga: Vision nie wspiera języka {l} (wspierane: {})", supported.join(", "));
            }
        }
        if chosen.is_empty() {
            chosen.push("en-US".into());
        }
        let ns: Vec<Retained<NSString>> = chosen.iter().map(|s| NSString::from_str(s)).collect();
        let refs: Vec<&NSString> = ns.iter().map(|s| &**s).collect();
        Ok(Self { langs: NSArray::from_slice(&refs), lang_list: chosen, fast: o.fast, correction: o.correction })
    }

    pub fn describe(&self) -> String {
        format!(
            "Apple Vision ({}; języki: {}; korekta: {})",
            if self.fast { "fast" } else { "accurate" },
            self.lang_list.join(","),
            self.correction
        )
    }

    pub fn recognize(&mut self, img: &RgbaImage) -> Result<Vec<OcrLine>> {
        objc2::rc::autoreleasepool(|_| {
            let bmp = encode_bmp(img);
            let data = NSData::with_bytes(&bmp);
            let opts = NSDictionary::new();
            let handler = VNImageRequestHandler::initWithData_options(VNImageRequestHandler::alloc(), &data, &opts);
            let req = VNRecognizeTextRequest::new();
            req.setRecognitionLevel(if self.fast {
                VNRequestTextRecognitionLevel::Fast
            } else {
                VNRequestTextRecognitionLevel::Accurate
            });
            req.setRecognitionLanguages(&self.langs);
            req.setUsesLanguageCorrection(self.correction);
            let r: &VNRequest = &req;
            let reqs = NSArray::from_slice(&[r]);
            handler
                .performRequests_error(&reqs)
                .map_err(|e| anyhow!("Vision: {}", e.localizedDescription()))?;
            let mut out = Vec::new();
            if let Some(results) = req.results() {
                for obs in results.iter() {
                    let cands = obs.topCandidates(1);
                    let Some(c) = cands.firstObject() else { continue };
                    let bb = unsafe { obs.boundingBox() };
                    out.push(OcrLine {
                        text: c.string().to_string(),
                        conf: c.confidence(),
                        x: bb.origin.x as f32,
                        y: (1.0 - (bb.origin.y + bb.size.height)) as f32,
                        h: bb.size.height as f32,
                    });
                }
            }
            Ok(out)
        })
    }
}

pub fn supported_languages() -> Vec<String> {
    let req = VNRecognizeTextRequest::new();
    req.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    match unsafe { req.supportedRecognitionLanguagesAndReturnError() } {
        Ok(arr) => arr.iter().map(|s| s.to_string()).collect(),
        Err(_) => vec![],
    }
}
